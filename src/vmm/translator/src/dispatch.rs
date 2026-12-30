use crate::{
    Devices, EXIT_BREAK, EXIT_REQUESTED, Error, Frontend, NO_DEVICES, SPLIT, Translator, Vcpu,
    WRITTEN,
    codegen::{self, FAULT, LOOKUP, PAGE_BITS, REQUESTED, SYSTEM, jump_set},
    memory::{Jump, flush},
    signals::{FLUSH, HOLD, JUMPS, KICK, MAP, STOP},
};
use std::{
    ptr,
    sync::{Arc, atomic::Ordering::SeqCst},
};
/// Takes a memory map a device write changed before the block goes on: a
/// flash bank leaving read-array mode unmaps itself, and the very next load
/// must reach it.
pub(crate) fn remapped<F: Frontend>(vcpu: &mut Vcpu<F::State>) {
    if vcpu.signals.exit.load(SeqCst) & MAP == 0 {
        return;
    }
    vcpu.signals.exit.fetch_and(!MAP, SeqCst);
    // SAFETY: run() set the translator, which outlives the call.
    let translator = unsafe { &*vcpu.head.translator.cast::<Translator<F>>() };
    translator.adopt_map(vcpu);
}

impl<F: Frontend> Translator<F> {
    pub fn run(&self, vcpu: &mut Vcpu<F::State>, devices: &mut dyn Devices) -> Result<u64, Error> {
        // SAFETY: Only this run reaches the devices, through the pointer,
        // which it resets before the borrow ends.
        vcpu.head.devices = unsafe {
            std::mem::transmute::<*mut (dyn Devices + '_), *mut (dyn Devices + 'static)>(
                ptr::from_mut(devices),
            )
        };
        vcpu.head.translator = ptr::from_ref(self).cast();
        self.shared.gate.enter();
        let host = codegen::fpcr();
        let result = self.dispatch(vcpu);
        codegen::set_fpcr(host);
        self.alone(vcpu);
        self.shared.gate.leave();
        vcpu.head.devices = NO_DEVICES;
        result
    }

    fn alone(&self, vcpu: &mut Vcpu<F::State>) {
        if vcpu.head.alone {
            vcpu.head.alone = false;
            self.shared.gate.release(&self.shared);
        }
    }

    fn adopt_map(&self, vcpu: &mut Vcpu<F::State>) {
        vcpu.map = Arc::clone(&self.map.lock().unwrap());
        vcpu.head.map = Arc::as_ptr(&vcpu.map);
        vcpu.flush();
    }

    fn attend(&self, vcpu: &mut Vcpu<F::State>) -> bool {
        let exit = vcpu.signals.exit.load(SeqCst);
        if exit & HOLD != 0 && !vcpu.head.alone {
            self.shared.gate.leave();
            self.shared.gate.enter();
            return true;
        }
        let asked = exit & (KICK | JUMPS | MAP | FLUSH);
        if asked != 0 {
            vcpu.signals.exit.fetch_and(!asked, SeqCst);
        }
        if asked & MAP != 0 {
            self.adopt_map(vcpu);
        } else if asked & FLUSH != 0 {
            vcpu.flush();
        } else if asked & JUMPS != 0 {
            vcpu.forget_jumps();
        }
        false
    }

    fn dispatch(&self, vcpu: &mut Vcpu<F::State>) -> Result<u64, Error> {
        let (mut site, mut once) = (None, false);
        loop {
            if vcpu.signals.exit.load(SeqCst) & STOP != 0 {
                return Ok(EXIT_REQUESTED);
            }
            if self.attend(vcpu) {
                site = None;
                continue;
            }
            if !once && F::attends(&vcpu.state) {
                let memory = vcpu.head.memory();
                if self.frontend().boundary(&mut vcpu.state, &memory)? {
                    site = None;
                }
                self.written(vcpu, memory);
            }
            // A line raised after this read kicks the code that runs next.
            let pending = vcpu.signals.pending();
            if pending != 0 && !once {
                let memory = vcpu.head.memory();
                let entered = self
                    .frontend()
                    .interrupt(&mut vcpu.state, &memory, pending)?;
                if entered {
                    site = None;
                }
                self.written(vcpu, memory);
            }
            if let Some(reason) = F::stopped(&vcpu.state) {
                return Ok(reason);
            }
            // SAFETY: `PC` is a `u64` field of the state.
            let next = unsafe {
                ptr::from_ref(&vcpu.state)
                    .cast::<u8>()
                    .add(F::PC as usize)
                    .cast::<u64>()
                    .read()
            };
            let mode = F::mode(&vcpu.state);
            let debugging = self.debugging.load(SeqCst);
            if debugging {
                let passing = vcpu.passing.take();
                let breakpoint = self.breakpoints.lock().unwrap().contains(&next);
                if breakpoint && !once && passing != Some(next) {
                    return Ok(EXIT_BREAK);
                }
            }
            // A vCPU running alone runs one instruction, a translation of
            // its own.
            let whole = !once && !debugging && !vcpu.head.alone;
            let chained = site.take().filter(|_| whole);
            let held = vcpu.jumps[jump_set(next)]
                .iter()
                .find(|jump| (jump.pc, jump.mode) == (next, mode))
                .map(|jump| jump.code)
                .filter(|_| chained.is_none() && whole);
            let code = if let Some(code) = held {
                code
            } else {
                let Some(code) = self.code(vcpu, next, mode, once, chained)? else {
                    once = false;
                    continue;
                };
                if whole && !std::mem::take(&mut vcpu.transient) {
                    vcpu.remember(Jump {
                        pc: next,
                        mode,
                        code,
                    });
                }
                code
            };
            let environment = F::environment(&vcpu.state);
            if environment != vcpu.environment {
                vcpu.environment = environment;
                vcpu.head.fpcr = codegen::control(environment);
            }
            let alone = vcpu.head.alone;
            let reason = (self.enter)(&mut vcpu.head, code as *const u8);
            let exceptions = codegen::exceptions(vcpu.head.fpsr);
            if exceptions != 0 {
                F::raised(&mut vcpu.state, exceptions);
            }
            once = false;
            // A split lock that stored into a page of translations runs
            // again once, still alone, or it would split again for ever.
            if !(alone && reason == FAULT && vcpu.head.fault == WRITTEN) {
                self.alone(vcpu);
            }
            let page = std::mem::replace(&mut vcpu.head.writing, u64::MAX);
            if page != u64::MAX {
                let hit = vcpu.map.find(page << PAGE_BITS).map_or(0, |region| {
                    region.granules(page) & vcpu.head.writing_granules
                });
                if hit != 0 {
                    self.invalidate(vcpu, page, hit);
                }
            }
            let stepped = vcpu.stepping && reason != REQUESTED;
            match reason {
                REQUESTED => {}
                SYSTEM => {
                    let (memory, operation) = (vcpu.head.memory(), vcpu.head.operation);
                    let changed = self
                        .frontend()
                        .system(&mut vcpu.state, &memory, operation)?;
                    if changed {
                        flush::<F>(&mut vcpu.head, u64::MAX);
                    }
                    self.written(vcpu, memory);
                }
                LOOKUP => {
                    // An exit of a translation run alone stays unlinked.
                    site = (vcpu.head.last != 0 && !alone).then_some(vcpu.head.last);
                    vcpu.lookups += 1;
                }
                FAULT if vcpu.head.fault == WRITTEN => {
                    vcpu.head.fault = 0;
                    let (page, granules) = (vcpu.head.fault_address, vcpu.head.fault_granules);
                    (vcpu.head.writing, vcpu.head.writing_granules) = (page, granules);
                    self.invalidate(vcpu, page, granules);
                    once = true;
                }
                FAULT if vcpu.head.fault == SPLIT => {
                    vcpu.head.fault = 0;
                    self.shared.gate.hold(&self.shared, &vcpu.signals);
                    vcpu.head.alone = true;
                }
                FAULT => {
                    let head = &mut vcpu.head;
                    head.fault = 0;
                    let (fault, address) = (head.fault_code, head.fault_address);
                    let memory = head.memory();
                    self.frontend()
                        .deliver(&mut vcpu.state, &memory, fault, address)?;
                    self.written(vcpu, memory);
                }
                reason => return Ok(reason),
            }
            if stepped && !once {
                vcpu.stepping = false;
                return Ok(EXIT_BREAK);
            }
        }
    }
}
