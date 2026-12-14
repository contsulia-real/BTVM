use std::sync::Arc;

use crate::memory::AccessKind;
use crate::tcim::{self, Control, MemoryAccess};

use super::{Controller, ExecState, Fault, FaultKind, ScheduleMode, Vm};

impl Vm {
    fn apply_control(&mut self, index: usize, control: Result<Control, Fault>) -> bool {
        let controller = &mut self.controllers[index];
        match control {
            Ok(Control::Continue(next_pc)) => controller.pc = next_pc,
            Ok(Control::SetFp { fp, next_pc }) => {
                controller.fp = fp;
                controller.pc = next_pc;
            }
            Ok(Control::Spawn {
                target,
                fp,
                next_pc,
            }) => {
                controller.pc = next_pc;
                let id = self.controllers.len() as i64;
                self.controllers.push(Controller::new(id, target, fp));
            }
            Ok(Control::BlockJoin(join)) => controller.joining = Some(join),
            Ok(Control::Syscall { .. }) => {
                unreachable!("SYSCALL executes through execute_serial")
            }
            Ok(Control::Halt) => controller.exec = ExecState::Halted,
            Err(fault) => controller.fail(fault),
        }
        self.controllers[index].exec != ExecState::Running
    }

    fn wake_joiners(&mut self) {
        if !self.controllers.iter().any(Controller::is_joining) {
            return;
        }
        if self.vector_backend.has_any_device_state() {
            self.vector_backend.invalidate_device_cache(&self.memory);
        }
        loop {
            let mut newly_faulted = false;
            for index in 0..self.controllers.len() {
                let Some(join) = self.controllers[index].joining else {
                    continue;
                };
                let state = self.controllers[join.target_cid as usize].exec;
                if state != ExecState::Running {
                    if let Err(error) =
                        self.memory
                            .check_range(join.dest_addr.into(), 1, AccessKind::Write)
                    {
                        let controller = &mut self.controllers[index];
                        controller.fail(Fault::from_memory(controller.pc, error));
                        newly_faulted = true;
                        continue;
                    }
                    let memory = Self::exclusive(&mut self.memory);
                    memory.write_trit_unchecked(join.dest_addr, state.to_trit());
                    if memory.has_writable_exec() {
                        memory.bump_code_epoch();
                    }
                    self.controllers[index].pc = join.next_pc;
                    self.controllers[index].joining = None;
                }
            }
            if !newly_faulted {
                break;
            }
        }
    }

    fn wake_waiting_io(&mut self, wait_if_idle: bool) -> bool {
        if !self.controllers.iter().any(Controller::is_waiting_io) {
            return false;
        }
        if !wait_if_idle {
            let woke = self.host.poll_waiters(0);
            let now_ns = self.host_monotonic_ns();
            for controller in &mut self.controllers {
                if let Some(pending) = controller.waiting_io
                    && (woke || pending.deadline_ns.is_some_and(|d| now_ns >= d))
                {
                    controller.waiting_io = None;
                }
            }
            return false;
        }

        let now_ns = self.host_monotonic_ns();
        let min_rem_ns = self
            .controllers
            .iter()
            .filter_map(|c| c.waiting_io.and_then(|p| p.deadline_ns))
            .map(|d| d - now_ns)
            .min();
        let wait_ms = match min_rem_ns {
            Some(rem) if rem <= 0 => 0,
            Some(rem) => ((rem + 999_999) / 1_000_000).clamp(1, 1) as u64,
            None if self.host.has_external_event_source() => 50,
            None => 0,
        };
        let woke = self.host.poll_waiters(wait_ms);
        let after_ns = self.host_monotonic_ns();
        let mut any_woke = false;
        for controller in &mut self.controllers {
            if let Some(pending) = controller.waiting_io
                && (woke || pending.deadline_ns.is_some_and(|d| after_ns >= d))
            {
                controller.waiting_io = None;
                any_woke = true;
            }
        }
        if any_woke {
            return true;
        }
        self.host.has_external_event_source()
            || self
                .controllers
                .iter()
                .any(|c| c.waiting_io.is_some_and(|p| p.deadline_ns.is_some()))
    }

    fn resolve_deadlock(&mut self) -> bool {
        if self
            .controllers
            .iter()
            .all(|controller| !controller.is_waiting())
        {
            return false;
        }

        let mut faulted_any = false;
        for controller in &mut self.controllers {
            if controller.is_waiting_io() {
                controller.fail(Fault {
                    kind: FaultKind::ControllerDeadlock,
                    pc: controller.pc,
                    detail: None,
                });
                faulted_any = true;
            }
        }
        if faulted_any {
            self.wake_joiners();
        }

        // With no ready controllers, every live joining controller has one edge to a live target.
        // Repeatedly remove the vertices with no incoming edge. Only cycle members remain.
        let mut incoming = vec![0; self.controllers.len()];
        for join in self
            .controllers
            .iter()
            .filter_map(|controller| controller.joining)
        {
            incoming[join.target_cid as usize] += 1;
        }
        let mut leaves: Vec<_> = self
            .controllers
            .iter()
            .enumerate()
            .filter(|(index, controller)| controller.is_joining() && incoming[*index] == 0)
            .map(|(index, _)| index)
            .collect();
        while let Some(index) = leaves.pop() {
            let target = self.controllers[index].joining.unwrap().target_cid as usize;
            incoming[target] -= 1;
            if incoming[target] == 0 {
                leaves.push(target);
            }
        }
        for (controller, degree) in self.controllers.iter_mut().zip(incoming) {
            if degree != 0 {
                controller.fail(Fault {
                    kind: FaultKind::ControllerDeadlock,
                    pc: controller.pc,
                    detail: None,
                });
                faulted_any = true;
            }
        }
        self.wake_joiners();
        faulted_any || !self.controllers.iter().all(|c| !c.is_waiting())
    }

    fn ready_from(&self, start: usize) -> Option<usize> {
        let len = self.controllers.len();
        (start..len)
            .chain(0..start)
            .find(|&i| self.controllers[i].is_ready())
    }

    fn execute_serial(&mut self, index: usize, plan: Result<tcim::Plan, Fault>) {
        if let Ok(ref p) = plan
            && !p.is_gpu_resident_candidate()
            && p.opcode != crate::isa::Opcode::HALT
        {
            if self.vector_backend.has_dirty_device_state() {
                self.sync_device_memory();
            }
            if p.writes_memory() && self.vector_backend.has_any_device_state() {
                self.vector_backend.invalidate_device_cache(&self.memory);
            }
        }
        let writes_exec = plan.as_ref().is_ok_and(|p| p.writes_exec_region);
        let cid = self.controllers[index].id();
        let control = plan.map(|plan| {
            self.record_execution(cid, plan.pc, plan.opcode);
            plan.commit(
                MemoryAccess::Exclusive(Self::exclusive(&mut self.memory)),
                &*self.vector_backend,
            );
            plan.control
        });
        if writes_exec {
            Self::exclusive(&mut self.memory).bump_code_epoch();
        }
        if let Ok(Control::Syscall {
            resp_addr,
            req,
            next_pc,
        }) = control
        {
            self.execute_syscall(index, resp_addr, req, next_pc);
        } else if self.apply_control(index, control) {
            self.wake_joiners();
        }
        self.cursor = (index + 1) % self.controllers.len();
    }

    fn execute_parallel_round(&mut self, first: usize) {
        if self.vector_backend.has_any_device_state() {
            self.vector_backend.invalidate_device_cache(&self.memory);
        }
        let len = self.controllers.len();
        let mut batch: Vec<(usize, tcim::Plan)> = Vec::new();
        for index in (first..len).chain(0..first) {
            if self
                .max_steps
                .is_some_and(|limit| self.executed_steps + (batch.len() as u64) >= limit)
            {
                break;
            }
            if !self.controllers[index].is_ready() {
                continue;
            }
            match tcim::plan(
                Self::exclusive(&mut self.memory),
                &mut self.decode_cache,
                &self.controllers,
                index,
                true,
            ) {
                Ok(plan)
                    if self.can_batch(index, &plan)
                        && batch.iter().all(|(_, other)| !plan.conflicts_with(other)) =>
                {
                    batch.push((index, plan));
                }
                plan if batch.is_empty() => {
                    self.execute_serial(index, plan);
                    return;
                }
                // Replan this instruction after committing the preceding ones, since their
                // writes may affect its operands, its instruction bytes or its fault.
                _ => break,
            }
        }

        if batch.len() == 1 {
            let (index, plan) = batch.pop().unwrap();
            if plan.commit_sharded(&mut self.memory, &mut self.pool, &self.vector_backend) {
                let cid = self.controllers[index].id();
                self.record_execution(cid, plan.pc, plan.opcode);
                self.single_runs += 1;
                if plan.writes_exec_region {
                    Self::exclusive(&mut self.memory).bump_code_epoch();
                }
                self.apply_control(index, Ok(plan.control));
                self.cursor = (index + 1) % len;
            } else {
                self.execute_serial(index, Ok(plan));
            }
            return;
        }
        for (index, plan) in &batch {
            let cid = self.controllers[*index].id();
            self.record_execution(cid, plan.pc, plan.opcode);
        }
        let batch = Arc::new(batch);
        let budget = (self.pool.capacity() / batch.len()).max(1) as i64;
        let mut tasks = Vec::with_capacity(batch.len() * (budget as usize));
        for i in 0..batch.len() {
            tcim::Plan::push_batch_tasks(
                &batch,
                i,
                budget,
                &self.memory,
                &self.vector_backend,
                &mut tasks,
            );
        }
        self.pool.execute(tasks);
        self.parallel_batches += 1;
        self.largest_batch = self.largest_batch.max(batch.len());
        let mut stopped = false;
        for &(index, ref plan) in batch.iter() {
            stopped |= self.apply_control(index, Ok(plan.control));
            self.cursor = (index + 1) % len;
        }
        if stopped {
            self.wake_joiners();
        }
    }

    fn can_batch(&self, index: usize, plan: &tcim::Plan) -> bool {
        // A HALT with waiters also commits their JOIN writes.
        let wakes_joiners = matches!(plan.control, Control::Halt)
            && self.controllers.iter().any(|controller| {
                controller
                    .joining
                    .is_some_and(|join| join.target_cid == index as i64)
            });
        !plan.requires_serial() && !wakes_joiners
    }

    pub(super) fn schedule(&mut self, mode: ScheduleMode) -> bool {
        self.wake_waiting_io(false);
        let Some(index) = self.ready_from(self.cursor) else {
            if self.wake_waiting_io(true) {
                return true;
            }
            return self.resolve_deadlock();
        };
        match mode {
            ScheduleMode::RoundRobin => {
                if self.vector_backend.has_dirty_device_state()
                    && !tcim::next_is_gpu_resident(
                        Self::exclusive(&mut self.memory),
                        &mut self.decode_cache,
                        self.controllers[index].pc,
                    )
                {
                    self.sync_device_memory();
                }
                let plan = tcim::plan(
                    Self::exclusive(&mut self.memory),
                    &mut self.decode_cache,
                    &self.controllers,
                    index,
                    false,
                );
                self.execute_serial(index, plan);
            }
            ScheduleMode::BankParallel => self.execute_parallel_round(index),
        }
        self.reap_deferred_dyna_libs();
        true
    }
}
