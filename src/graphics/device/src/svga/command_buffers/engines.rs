use super::*;

impl State {
    /// Runs a node's turn at the guest's doorbell when the node holds nothing
    /// but the kernel-built buffer just rung: object definitions, grants and
    /// paging, which the driver and the OS's memory manager wait for one at a
    /// time and which need no draw, so waking the device thread for each
    /// would serialize that wake-up into every allocation.
    pub fn command_doorbell(&mut self, node: usize) {
        let commands = self.commands();
        let n = &commands.nodes[node];
        let lone = n.queue.len() == 1
            && n.decoding.is_none()
            && commands.current.is_none()
            && n.queue.front().is_some_and(|cb| {
                cb.extension && !cb.started && cb.descriptor.flags & ext::FLAG_KERNEL != 0
            });
        if !lone || self.draw_pending || self.shader_pending != 0 || self.command_waiting {
            return;
        }
        if node == RENDER {
            self.render_run();
            self.command_retire(RENDER);
        } else {
            self.copy_run();
        }
    }

    /// The render buffer to start: `Err` while an aborted one must retire
    /// first.
    fn render_next(&self) -> Result<Option<u64>, ()> {
        let open = self.render_open();
        for (admitted, cb) in self.commands().nodes[RENDER].queue.iter().enumerate() {
            if !cb.started {
                // The extension's driver admits two buffers a node; VMware's
                // drivers queue many small ones, which decode while the GPU
                // runs the ones before.
                let limit = if cb.extension { 2 } else { MAX_QUEUED };
                // A scan the backend works for finishes during a preemption.
                let scanning = self.pipelines_working(cb.ticket);
                return Ok((admitted < limit && open || scanning).then_some(cb.ticket));
            }
            if cb.aborted {
                // Reset must let committed work retire.
                return Err(());
            }
        }
        Ok(None)
    }

    pub fn render_open(&self) -> bool {
        self.extension
            .as_deref()
            .is_none_or(|e| !e.negotiated || !e.nodes[RENDER].preempt && e.powered)
    }

    pub(super) fn render_run(&mut self) {
        self.command_retire(RENDER);
        self.extension_pump();
        let ticket = match self.commands().nodes[RENDER].decoding {
            Some(ticket) => Some(ticket),
            None => match self.render_next() {
                Ok(None) => {
                    if !self.draw_pending && self.shader_pending == 0 && !self.paging_release() {
                        self.stat_errors += 1;
                        trace_vmware_3d_command_error(
                            0,
                            0,
                            c"deferred paging realization release failed",
                        );
                    }
                    None
                }
                Ok(ticket) => ticket,
                Err(()) => None,
            },
        };
        if let Some(ticket) = ticket {
            self.commands_mut().current = Some((RENDER, ticket));
            if let Some(done) = self.render_step(ticket) {
                self.render_finish(ticket, done);
            }
        }
        self.commands_mut().current = None;
        self.extension_pump();
        let busy = self.command_buffer_busy();
        self.syncing |= busy;
        if busy {
            // Yield to device timers while decoding. A buffer waiting for the
            // GPU wakes the decoder when it completes, so the timer is only a
            // fallback then.
            let delay = if ticket.is_none() && self.commands().nodes[COPY].decoding.is_none() {
                i64::from(THUFUR_MS)
            } else if self.shaders_translating {
                // A translation's end wakes the decoder.
                i64::from(THUFUR_MS)
            } else if self.command_waiting {
                100 * i64::from(THUFUR_US)
            } else if self.draws_queued {
                20 * i64::from(THUFUR_US)
            } else {
                1
            };
            self.command_wake_at(self.now() + delay, true);
        }
    }

    fn render_step(&mut self, ticket: u64) -> Option<Done> {
        if self.cb(RENDER, ticket).aborted {
            let drawing = self.draw_pending || self.shader_pending != 0;
            if drawing && self.async_ops().poll() == Status::Pending
                || self.readback_active && self.async_ops().read_poll().0 == Status::Pending
            {
                return None;
            }
            if drawing || self.readback_active {
                self.async_ops().discard();
            }
            if self.batch_active {
                self.async_batch().submit();
                self.batch_active = false;
            }
            return Some(Done::default());
        }
        if self.draw_pending || self.shader_pending != 0 {
            self.draw_result = self.async_ops().poll();
            if self.draw_result == Status::Pending {
                return None;
            }
            self.command_waiting = false;
        } else if self.command_waiting && !self.readback_active && !self.batch_failed {
            // A pending fence needs no repeated decoding or destination
            // mapping: the command retries once completion or failure is
            // observable.
            if self.async_batch().poll() > 0 {
                return None;
            }
            self.command_waiting = false;
        }
        if !self.paging_release() {
            return Some(Done::failed(c"deferred paging realization release failed"));
        }
        let cb = self.cb(RENDER, ticket);
        if !cb.started && cb.extension && cb.descriptor.flags & ext::FLAG_PAGING == 0 {
            // The pipelines it marks build before it starts: until then a
            // preemption can return it to its driver, and other contexts run.
            let previous = self.command_dx_context;
            self.command_dx_context = cb.descriptor.context;
            let data = mem::take(&mut self.cb_mut(RENDER, ticket).data);
            let prepared = self.pipelines_ahead(ticket, self.command_dx_context, &data);
            self.command_dx_context = previous;
            let cb = self.cb_mut(RENDER, ticket);
            (cb.data, cb.prepared) = (data, prepared);
            prepared?;
        }
        if self.translations_ahead(ticket) {
            return None;
        }
        if !self.cb(RENDER, ticket).started && !self.render_open() {
            return None;
        }
        if !self.cb(RENDER, ticket).started
            && let Some(done) = self.render_start(ticket)
        {
            return Some(done);
        }
        let cb = self.cb(RENDER, ticket);
        if cb.extension && cb.descriptor.flags & ext::FLAG_PAGING != 0 {
            // CPU paging touches resources only after older GPU users
            // retire.
            if !self.commands().nodes[RENDER].leads(ticket) {
                self.command_waiting = true;
                return None;
            }
            let fault = self.run_paging(RENDER, ticket);
            self.command_waiting = false;
            if fault == u32::MAX {
                return None;
            }
            let cb = self.cb_mut(RENDER, ticket);
            cb.fault = fault;
            let status = if fault != 0 { COMMAND_ERROR } else { COMPLETED };
            return Some(Done {
                status,
                error: cb.paging.offset,
                ..Done::default()
            });
        }
        // Cold work on queued draws must not hold this thread at a backend
        // join.
        self.draws_queued = self.async_ops().queued() == Queue::Blocked;
        if self.draws_queued {
            return None;
        }
        let errors = self.stat_errors;
        let previous = self.fifo_register(SVGA_FIFO_STOP).load(Ordering::Relaxed);
        self.command_active = true;
        self.fifo_run();
        self.command_active = false;
        if !self.command_waiting && !self.residency_scope(false) {
            self.stat_errors += 1;
        }
        let queued = self.fifo_length() != 0;
        if self.batch_failed
            || self.stat_errors != errors
            || queued && self.fifo_stop == previous && !self.command_waiting
        {
            let error = self.cb(RENDER, ticket).offset + self.fifo_stop - START;
            return Some(Done {
                status: COMMAND_ERROR,
                error,
                ..Done::default()
            });
        }
        if queued {
            return None;
        }
        if self.async_ops().queued() != Queue::Empty {
            // The buffer seals once its queued draws have encoded.
            self.draws_queued = true;
            return None;
        }
        self.targets_pending();
        Some(Done::default())
    }

    /// Until pre-scanned shader translations finish, a preemption can still
    /// return this buffer to its driver.
    fn translations_ahead(&mut self, ticket: u64) -> bool {
        self.shaders_translating = false;
        let cb = self.cb(RENDER, ticket);
        if cb.started || !cb.extension || cb.descriptor.flags & ext::FLAG_PAGING != 0 {
            return false;
        }
        let cid = cb.descriptor.context;
        let wake = crate::svga::command_buffers::command_buffer_wake;
        let data = self.wake_data();
        let mut pending = match self.cb_mut(RENDER, ticket).translations.take() {
            Some(pending) => pending,
            None if self.dx_exists(cid) => {
                let batch = mem::take(&mut self.cb_mut(RENDER, ticket).data);
                let found = self.dx_shaders_ahead(cid, &batch);
                self.cb_mut(RENDER, ticket).data = batch;
                let async_ops = self.async_ops();
                found
                    .into_iter()
                    .filter(|(stage, tokens)| {
                        async_ops.shader_prefetch(*stage, tokens, wake, data) == Status::Pending
                    })
                    .collect()
            }
            None => Vec::new(),
        };
        // They end in any order; the first one standing is asked again.
        while let Some((stage, tokens)) = pending.first() {
            if self.async_ops().shader_prefetch(*stage, tokens, wake, data) == Status::Pending {
                break;
            }
            pending.remove(0);
        }
        self.shaders_translating = !pending.is_empty();
        self.cb_mut(RENDER, ticket).translations = Some(pending);
        self.shaders_translating
    }

    fn render_start(&mut self, ticket: u64) -> Option<Done> {
        self.commands_mut().nodes[RENDER].decoding = Some(ticket);
        self.cb_mut(RENDER, ticket).started = true;
        self.trace_ticket(c"start", RENDER, ticket);
        let cb = self.cb(RENDER, ticket);
        let (extension, fault, context) = (cb.extension, cb.fault, cb.descriptor.context);
        if extension && (fault != 0 || self.ext().contexts[context as usize].stopped) {
            self.cb_mut(RENDER, ticket).fault = if fault != 0 {
                fault
            } else {
                ext::FAULT_CONTEXT
            };
            return Some(Done {
                status: COMMAND_ERROR,
                ..Done::default()
            });
        }
        let completed = if extension {
            self.ext().nodes[RENDER].completed
        } else {
            self.command_serial
        };
        if self.commands().nodes[RENDER].completion.is_null() {
            let node = self.completion().node(RENDER as u32, completed);
            self.commands_mut().nodes[RENDER].completion = node;
        }
        let node = self.commands().nodes[RENDER].completion;
        let serial = if extension {
            self.cb(RENDER, ticket).descriptor.serial
        } else {
            self.command_serial + 1
        };
        if node.is_null() || serial == 0 || !self.completion().begin(node, serial) {
            return Some(Done::failed(c"cannot begin host submission"));
        }
        if !extension {
            self.command_serial = serial;
        }
        self.cb_mut(RENDER, ticket).began = true;
        // An earlier submission may define the DX context this one uses.
        let cb = self.cb(RENDER, ticket);
        let (flags, dx_context) = (cb.flags, cb.dx_context);
        if !extension && flags & DX_CONTEXT != 0 && !self.dx_exists(dx_context) {
            return Some(Done {
                status: HEADER_ERROR,
                reason: c"invalid command buffer DX context",
                ..Done::default()
            });
        }
        let data = mem::take(&mut self.cb_mut(RENDER, ticket).data);
        // SAFETY: The FIFO staging holds a whole buffer past its registers.
        let staging = unsafe {
            std::slice::from_raw_parts_mut(self.fifo_ptr.add(START as usize), data.len())
        };
        staging.copy_from_slice(&data);
        self.fifo_register(SVGA_FIFO_NEXT)
            .store(START + data.len() as u32, Ordering::Relaxed);
        self.fifo_register(SVGA_FIFO_STOP)
            .store(START, Ordering::Relaxed);
        self.cb_mut(RENDER, ticket).data = data;
        self.command_dx_context = if flags & DX_CONTEXT != 0 {
            dx_context
        } else {
            u32::MAX
        };
        None
    }

    fn run_paging(&mut self, node: usize, ticket: u64) -> u32 {
        let cb = self.cb_mut(node, ticket);
        let (data, mut paging) = (mem::take(&mut cb.data), cb.paging);
        let fault = self.extension_paging(node, &data, &mut paging);
        let cb = self.cb_mut(node, ticket);
        (cb.data, cb.paging) = (data, paging);
        fault
    }

    fn render_finish(&mut self, ticket: u64, mut done: Done) {
        self.pipelines_restore();
        if self.shader_pending != 0 {
            self.async_ops().discard();
            self.shader_pending = 0;
        }
        let mips = mem::take(&mut self.cb_mut(RENDER, ticket).mips);
        if self.cb(RENDER, ticket).extension
            && done.status == COMPLETED
            && !self.paging_prepare(&mips)
        {
            done = Done::failed(c"paging source mip preparation failed");
        }
        self.residency_scope(false);
        let cb = self.cb_mut(RENDER, ticket);
        cb.mips = mips;
        (cb.status, cb.error, cb.reason, cb.decoded) = (done.status, done.error, done.reason, true);
        let (extension, engine, context, began) =
            (cb.extension, cb.engine, cb.descriptor.context, cb.began);
        let replayed = cb.replayed;
        self.trace_ticket(c"decode", RENDER, ticket);
        if extension
            && !replayed
            && done.status != COMPLETED
            && let Some(c) = self
                .ext_mut()
                .contexts
                .get_mut(context as usize)
                .filter(|c| c.defined && c.node as usize == engine)
        {
            c.stopped = true;
        }
        if began {
            self.seal(RENDER, ticket, c"cannot seal host submission");
        }
        self.commands_mut().nodes[RENDER].decoding = None;
        // A token owns the failed submission: do not poison later contexts.
        if !self.cb(RENDER, ticket).token.is_null() {
            self.batch_failed = false;
        }
        (
            self.command_waiting,
            self.readback_active,
            self.draw_pending,
        ) = (false, false, false);
        self.fifo_register(SVGA_FIFO_NEXT)
            .store(START, Ordering::Relaxed);
        self.fifo_register(SVGA_FIFO_STOP)
            .store(START, Ordering::Relaxed);
        self.commands_mut().current = None;
        self.command_retire(RENDER);
    }

    fn seal(&mut self, node: usize, ticket: u64, reason: &'static CStr) -> bool {
        let completion = self.commands().nodes[node].completion;
        let data = self.wake_data();
        let mut token = ptr::null_mut();
        let sealed =
            self.completion()
                .seal(completion, &mut token, Some(command_buffer_wake), data);
        let cb = self.cb_mut(node, ticket);
        cb.token = token;
        if !sealed {
            (cb.status, cb.reason) = (COMMAND_ERROR, reason);
        }
        sealed
    }

    pub(super) fn copy_run(&mut self) {
        if !self.extension_enabled() {
            return;
        }
        self.command_retire(COPY);
        let open = self.ext().powered && !self.ext().nodes[COPY].preempt;
        let node = &self.commands().nodes[COPY];
        let next = || {
            let mut admitted = 0;
            for cb in &node.queue {
                if !cb.started {
                    return Some(cb.ticket);
                }
                admitted += 1;
                if cb.aborted || admitted >= 2 {
                    return None;
                }
            }
            None
        };
        let Some(ticket) = node.decoding.or_else(|| next().filter(|_| open)) else {
            return;
        };
        self.commands_mut().current = Some((COPY, ticket));
        if self.copy_step(ticket) {
            self.copy_finish(ticket);
        }
        self.commands_mut().current = None;
    }

    fn copy_step(&mut self, ticket: u64) -> bool {
        if !self.cb(COPY, ticket).started {
            self.commands_mut().nodes[COPY].decoding = Some(ticket);
            self.cb_mut(COPY, ticket).started = true;
            self.trace_ticket(c"start", COPY, ticket);
            let cb = self.cb(COPY, ticket);
            if cb.fault != 0 || self.ext().contexts[cb.descriptor.context as usize].stopped {
                let cb = self.cb_mut(COPY, ticket);
                cb.fault = if cb.fault != 0 {
                    cb.fault
                } else {
                    ext::FAULT_CONTEXT
                };
                return true;
            }
            if self.commands().nodes[COPY].completion.is_null() {
                let completed = self.ext().nodes[COPY].completed;
                self.commands_mut().nodes[COPY].completion =
                    self.completion().node(COPY as u32, completed);
            }
            let node = self.commands().nodes[COPY].completion;
            let serial = self.cb(COPY, ticket).descriptor.serial;
            if node.is_null() || !self.completion().begin(node, serial) {
                self.cb_mut(COPY, ticket).fault = ext::FAULT_GPU;
                return true;
            }
            self.cb_mut(COPY, ticket).began = true;
        }
        let cb = self.cb(COPY, ticket);
        if cb.aborted || cb.fault != 0 {
            return true;
        }
        // CPU paging steps observe the preceding buffer's completed bytes.
        if !self.commands().nodes[COPY].leads(ticket) {
            return false;
        }
        let fault = self.run_paging(COPY, ticket);
        self.cb_mut(COPY, ticket).fault = if fault == u32::MAX { 0 } else { fault };
        fault != u32::MAX
    }

    fn copy_finish(&mut self, ticket: u64) {
        let node = &self.commands().nodes[COPY];
        if node.readback_active {
            if self.copies().read_poll(node.completion) == Status::Pending {
                return;
            }
            self.commands_mut().nodes[COPY].readback_active = false;
        }
        let cb = self.cb_mut(COPY, ticket);
        cb.status = if cb.fault != 0 {
            COMMAND_ERROR
        } else {
            COMPLETED
        };
        (cb.error, cb.reason, cb.decoded) =
            (cb.paging.offset, c"copy/paging command rejected", true);
        let began = cb.began;
        self.trace_ticket(c"decode", COPY, ticket);
        if began && !self.seal(COPY, ticket, c"copy/paging command rejected") {
            self.cb_mut(COPY, ticket).fault = ext::FAULT_GPU;
        }
        self.commands_mut().nodes[COPY].decoding = None;
        self.commands_mut().current = None;
        self.command_retire(COPY);
    }
}
