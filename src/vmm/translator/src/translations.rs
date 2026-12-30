use crate::{
    Access, BEYOND, Error, Frontend, Head, Inner, Key, Memory, SINGLE, Translation, Translator,
    Vcpu,
    codegen::{Codegen, Helpers, PAGE_BITS},
    ir,
    memory::{
        Flush, Jump, Map, Place, Region, atomic, exchange, flush, granules, load, reached, resolve,
        same, store,
    },
    signals::JUMPS,
};
use std::{collections::HashSet, sync::atomic::Ordering::SeqCst};
/// Jump-cache miss helper so previously translated blocks avoid a trip through
/// the dispatcher (common after an address-space switch).
extern "C" fn find<F: Frontend>(head: *mut Head, pc: u64, mode: u64) -> u64 {
    // SAFETY: Generated code passes the running vCPU's head, which starts
    // its context, and run() set the translator that outlives the call.
    let (vcpu, translator) = unsafe {
        let translator = (*head).translator.cast::<Translator<F>>();
        (&mut *head.cast::<Vcpu<F::State>>(), &*translator)
    };
    translator.found(vcpu, pc, mode).unwrap_or(0)
}

/// Whether a jump-cache entry for `translation` may outlast the address
/// space where its first page does: it stops at that page.
fn lasting(translation: &Translation) -> bool {
    translation.pages[0] == translation.pages[1]
}

const ROUTINES: usize = 1 << 12;

struct Compiled {
    code: u64,
    end: u64,
    next: Option<(u64, *mut u8)>,
    transient: bool,
    guest_instructions: u32,
    bytes: usize,
}

impl Inner {
    fn link(&mut self, site: u64, translation: Translation) {
        let [first, second] = translation.pages;
        // What a page's next page holds differs by address space.
        if first == second
            && let Some(word) = Codegen::link(site, translation.code)
        {
            self.cache.patch(site, word);
            self.links
                .entry(first)
                .or_default()
                .push((site, translation.code));
        }
    }
}

impl<F: Frontend> Translator<F> {
    pub(crate) fn wrote(&self, map: &Map, address: u64, len: u64) {
        let mut dropped = false;
        for (page, granules) in reached(address, len) {
            if let Some(region) = map.find(page << PAGE_BITS)
                && region.granules(page) & granules != 0
            {
                self.drop_granules(&mut self.inner(), Some(region), page, granules);
                dropped = true;
            }
        }
        if dropped {
            self.shared.request(JUMPS);
        }
    }

    pub(crate) fn drop_granules(
        &self,
        inner: &mut Inner,
        region: Option<&Region>,
        page: u64,
        granules: u64,
    ) {
        self.drops.fetch_add(1, SeqCst);
        let Inner {
            cache,
            pages,
            links,
            stats,
        } = inner;
        let (gone, kept): (Vec<_>, Vec<_>) = pages
            .remove(&page)
            .unwrap_or_default()
            .into_iter()
            .partition(|(_, read)| read & granules != 0);
        let mut blocks = self.blocks_mut();
        let codes: HashSet<u64> = gone
            .iter()
            .filter_map(|(key, _)| blocks.remove(key))
            .map(|translation| translation.code)
            .collect();
        drop(blocks);
        if let Some(region) = region {
            region.set(page, kept.iter().fold(0, |all, (_, read)| all | read));
        }
        if !kept.is_empty() {
            pages.insert(page, kept);
        }
        if let Some(sites) = links.get_mut(&page) {
            sites.retain(|&(site, target)| {
                let gone = codes.contains(&target);
                if gone {
                    cache.patch(site, Codegen::unlinked(site));
                }
                !gone
            });
            if sites.is_empty() {
                links.remove(&page);
            }
        }
        stats.invalidations += 1;
    }

    fn mark(&self, vcpu: &Vcpu<F::State>, page: u64, host: *mut u8, granules: u64) {
        let mark = vcpu
            .map
            .find(page << PAGE_BITS)
            .is_some_and(|region| region.mark(page, granules));
        if mark {
            self.shared
                .protect(host as u64 & !((1 << PAGE_BITS) - 1), 1 << PAGE_BITS);
        }
    }

    fn compile(
        &self,
        vcpu: &mut Vcpu<F::State>,
        (pc, mode, host): (u64, u64, *mut u8),
        limit: u32,
    ) -> Result<Option<Compiled>, Error> {
        let mask = (1 << PAGE_BITS) - 1;
        let rest = (mask + 1 - (pc & mask)) as usize;
        let len = F::fetch_bytes(rest, limit).min(rest + BEYOND);
        let next = if len > rest
            && let Ok(Place::Ram(next, physical)) =
                resolve::<F>(vcpu, pc.wrapping_add(rest as u64), Access::Execute)
        {
            Some((next, physical))
        } else {
            None
        };
        // The code as read, which the block is checked against once its
        // granules are marked.
        let mut code = std::mem::take(&mut vcpu.bytes);
        code.clear();
        // SAFETY: The rest of the page lies in memory; so does the next page
        // where it maps.
        unsafe {
            code.extend_from_slice(std::slice::from_raw_parts(host, rest.min(len)));
            if let Some((next, _)) = next {
                code.extend_from_slice(std::slice::from_raw_parts(next, len - rest));
            }
        }
        let mut block = ir::Block::default();
        let translated = self.frontend.translate(pc, mode, &code, limit, &mut block);
        vcpu.bytes = code;
        translated?;
        let helpers = Helpers {
            load: load::<F>,
            store: store::<F>,
            exchange: exchange::<F>,
            atomic: atomic::<F>,
            flush: flush::<F>,
            find: find::<F>,
        };
        let tlb = F::tlb(&vcpu.state);
        let mut need = (!vcpu.span.current(self.epoch.load(SeqCst))).then_some(0);
        let (code, bytes) = loop {
            if let Some(need) = need.take() {
                let Some(mut span) = self.inner().cache.span(need + ROUTINES) else {
                    return Ok(None);
                };
                let routines = vcpu.codegen.routines(span.next(), &helpers);
                span.add(&routines).expect("a span's routines fit");
                vcpu.span = span;
            }
            let base = vcpu.span.next();
            let code =
                vcpu.codegen
                    .translate(&block, pc, (mode, tlb), F::unused(mode), &helpers, base)?;
            if let Some(address) = vcpu.span.add(&code) {
                break (address, code.len());
            }
            // No region would ever hold it: taking them all back would go on
            // for ever.
            if !self.inner().cache.holds(code.len() + ROUTINES) {
                return Err(Error("the code cache is too small for a block".into()));
            }
            need = Some(code.len());
        };
        let crosses = block.end.wrapping_sub(1) >> PAGE_BITS != pc >> PAGE_BITS;
        Ok(Some(Compiled {
            code,
            end: block.end,
            next: next
                .filter(|_| crosses)
                .map(|(host, physical)| (physical >> PAGE_BITS, host)),
            transient: block.transient,
            guest_instructions: block.guest_instructions,
            bytes,
        }))
    }

    fn evict(&self, vcpu: &Vcpu<F::State>) -> Result<(), Error> {
        let alone = vcpu.head.alone;
        if !alone {
            self.shared.gate.hold(&self.shared, &vcpu.signals);
        }
        let result = self.drop_region(vcpu);
        if !alone {
            self.shared.gate.release(&self.shared);
        }
        result
    }

    fn drop_region(&self, vcpu: &Vcpu<F::State>) -> Result<(), Error> {
        let mut inner = self.inner();
        if inner.cache.fresh() {
            return Err(Error("the code cache is too small for a block".into()));
        }
        let range = inner.cache.advance();
        self.epoch.store(inner.cache.epoch(), SeqCst);
        let Some(range) = range else {
            return Ok(());
        };
        self.drops.fetch_add(1, SeqCst);
        let mut gone = HashSet::new();
        let mut touched = HashSet::new();
        self.blocks_mut().retain(|key, translation| {
            let kept = !range.contains(&translation.code);
            if !kept {
                gone.insert(*key);
                touched.extend(translation.pages);
            }
            kept
        });
        let Inner {
            cache,
            pages,
            links,
            stats,
        } = &mut *inner;
        for page in touched {
            let Some(keys) = pages.get_mut(&page) else {
                continue;
            };
            keys.retain(|(key, _)| !gone.contains(key));
            if let Some(region) = vcpu.map.find(page << PAGE_BITS) {
                region.set(page, keys.iter().fold(0, |all, (_, read)| all | read));
            }
            if keys.is_empty() {
                pages.remove(&page);
            }
        }
        links.retain(|_, sites| {
            sites.retain(|&(site, target)| {
                if range.contains(&site) {
                    return false;
                }
                if range.contains(&target) {
                    cache.patch(site, Codegen::unlinked(site));
                    return false;
                }
                true
            });
            !sites.is_empty()
        });
        stats.evictions += 1;
        drop(inner);
        self.shared.request(JUMPS);
        Ok(())
    }

    /// Drops every translation, while no vCPU runs one.
    pub(crate) fn clear(&self) {
        {
            let mut inner = self.inner();
            inner.cache.reset();
            self.epoch.store(inner.cache.epoch(), SeqCst);
            self.blocks_mut().clear();
            inner.pages.clear();
            inner.links.clear();
            inner.stats.resets += 1;
        }
        for region in &self.map.lock().unwrap().0 {
            region.clear();
        }
        self.shared.request(JUMPS);
    }

    pub(crate) fn code(
        &self,
        vcpu: &mut Vcpu<F::State>,
        pc: u64,
        mode: u64,
        once: bool,
        site: Option<u64>,
    ) -> Result<Option<u64>, Error> {
        let (host, physical) = match resolve::<F>(vcpu, pc, Access::Execute) {
            Ok(Place::Ram(host, physical)) => (host, physical),
            Ok(Place::Device(_)) => {
                return Err(Error(format!("no memory holds the code at {pc:#x}")));
            }
            Err(fault) => {
                let memory = vcpu.head.memory();
                self.frontend()
                    .deliver(&mut vcpu.state, &memory, fault, pc)?;
                self.written(vcpu, memory);
                return Ok(None);
            }
        };
        let page = physical >> PAGE_BITS;
        let single = self.debugging.load(SeqCst) || vcpu.head.alone;
        let key = (pc, physical, if single { mode | SINGLE } else { mode });
        vcpu.lasting = false;
        if !once {
            let found = self.blocks().get(&key).copied();
            if let Some(translation) = found.filter(|found| self.holds(vcpu, pc, found)) {
                if let Some(site) = site {
                    self.link(&key, site, translation);
                }
                vcpu.lasting = lasting(&translation);
                return Ok(Some(translation.code));
            }
        }
        let drops = self.drops.load(SeqCst);
        let limit = if once || single { 1 } else { u32::MAX };
        let Some(compiled) = self.compile(vcpu, (pc, mode, host), limit)? else {
            self.evict(vcpu)?;
            return self.code(vcpu, pc, mode, once, None);
        };
        let Compiled {
            code, end, next, ..
        } = compiled;
        vcpu.transient = compiled.transient;
        let mut inner = self.inner();
        inner.stats.blocks += 1;
        inner.stats.guest_instructions += u64::from(compiled.guest_instructions);
        inner.stats.code_bytes += compiled.bytes as u64;
        if once || compiled.transient {
            drop(inner);
            return Ok(Some(code));
        }
        // The granules it read are marked first, so a store from then on
        // drops it; one before changed the bytes, which it then checks.
        let offset = pc & ((1 << PAGE_BITS) - 1);
        let len = end.wrapping_sub(pc);
        let first = len.min((1 << PAGE_BITS) - offset);
        let read = [granules(offset, first), granules(0, len - first)];
        drop(inner);
        self.mark(vcpu, page, host, read[0]);
        // SAFETY: The block's bytes lie in its pages, as when it read them.
        let mut held = unsafe { same(host, &vcpu.bytes[..first as usize]) };
        if let Some((next, next_host)) = next {
            self.mark(vcpu, next, next_host, read[1]);
            let rest = ((1 << PAGE_BITS) - offset) as usize;
            let second = &vcpu.bytes[rest..rest + (len - first) as usize];
            // SAFETY: The second page still maps the bytes read across the boundary.
            held &= unsafe { same(next_host, second) };
        }
        let mut inner = self.inner();
        // A page it reads may have changed: this one run is all it is good
        // for.
        if !held || self.drops.load(SeqCst) != drops {
            vcpu.transient = true;
            return Ok(Some(code));
        }
        let pages = [page, next.map_or(page, |(next, _)| next)];
        let found = self.blocks().get(&key).copied();
        if let Some(translation) = found.filter(|found| found.pages == pages) {
            if let Some(site) = site {
                inner.link(site, translation);
            }
            vcpu.lasting = lasting(&translation);
            return Ok(Some(translation.code));
        }
        let translation = Translation { code, pages };
        self.blocks_mut().insert(key, translation);
        vcpu.lasting = lasting(&translation);
        for (page, read) in pages
            .into_iter()
            .zip(read)
            .take(if next.is_some() { 2 } else { 1 })
        {
            inner.pages.entry(page).or_default().push((key, read));
        }
        if let Some(site) = site {
            inner.link(site, translation);
        }
        Ok(Some(code))
    }

    /// Whether a translation of the block at `pc` holds what it runs now:
    /// a page may have another page after it in this address space.
    fn holds(&self, vcpu: &mut Vcpu<F::State>, pc: u64, translation: &Translation) -> bool {
        let [first, second] = translation.pages;
        let next = (pc | ((1 << PAGE_BITS) - 1)).wrapping_add(1);
        first == second
            || matches!(
                resolve::<F>(vcpu, next, Access::Execute),
                Ok(Place::Ram(_, physical)) if physical >> PAGE_BITS == second
            )
    }

    /// Chains `site` to `translation` only if the lock is uncontended; the exit
    /// will retry later.
    fn link(&self, key: &Key, site: u64, translation: Translation) {
        if let Ok(mut inner) = self.inner.try_lock()
            && self.blocks().get(key) == Some(&translation)
        {
            inner.link(site, translation);
        }
    }

    fn found(&self, vcpu: &mut Vcpu<F::State>, pc: u64, mode: u64) -> Option<u64> {
        // What ran once for a store or a split lock must end before the
        // dispatcher lets the others go.
        if self.debugging.load(SeqCst) || vcpu.head.alone || vcpu.head.writing != u64::MAX {
            return None;
        }
        let Ok(Place::Ram(_, physical)) = resolve::<F>(vcpu, pc, Access::Execute) else {
            return None;
        };
        let translation = self.blocks().get(&(pc, physical, mode)).copied()?;
        if !self.holds(vcpu, pc, &translation) {
            return None;
        }
        vcpu.lasting = lasting(&translation);
        vcpu.remember(Jump {
            pc,
            mode,
            code: translation.code,
        });
        Some(translation.code)
    }

    pub(crate) fn frontend(&self) -> &F {
        &self.frontend
    }

    pub(crate) fn invalidate(&self, vcpu: &Vcpu<F::State>, page: u64, granules: u64) {
        let region = vcpu.map.find(page << PAGE_BITS);
        self.drop_granules(&mut self.inner(), region, page, granules);
        self.shared.request(JUMPS);
    }

    pub(crate) fn written(&self, vcpu: &mut Vcpu<F::State>, memory: Memory) {
        match memory.flushed.get() {
            Flush::None => {}
            Flush::AddressSpace => vcpu.switch(),
            Flush::Local => vcpu.flush(),
            Flush::All => {
                self.flush();
                self.shared.gate.synchronize(&self.shared, &vcpu.signals);
            }
        }
        for (page, granules) in memory.written.into_inner() {
            let hit = vcpu
                .map
                .find(page << PAGE_BITS)
                .map_or(0, |region| region.granules(page) & granules);
            if hit != 0 {
                self.invalidate(vcpu, page, hit);
            }
        }
    }
}
