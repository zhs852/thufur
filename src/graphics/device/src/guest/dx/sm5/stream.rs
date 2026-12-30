use crate::base::*;
use crate::guest::sm5;
use crate::guest::wire::*;

const DECLARATIONS_BYTES: usize = 8192;

impl State {
    pub fn dx_stream_command(&mut self, w: &[u32]) -> R {
        if !self.native() || w.len() != 4 {
            return Err(c"invalid native MOB stream-output binding");
        }
        let cid = self.selected_dx();
        let entry = self
            .dx_exists(cid)
            .then(|| self.dx_entry::<DxStreamOutput>(cid, w[0]))
            .flatten();
        let plan = sm5::stream_binding(entry.as_ref().map(|entry| entry.bytes()), w)?;
        let mut declarations = vec![0; DECLARATIONS_BYTES];
        let backed = plan.mob == INVALID
            || (self.mob_check(plan.mob, plan.offset.into(), plan.size.into(), false)
                && self.mob_read(
                    plan.mob,
                    plan.offset.into(),
                    &mut declarations[..plan.bytes as usize],
                ));
        if !backed || self.sm5_init().is_none() {
            return Err(c"MOB stream-output backing is unavailable");
        }
        let data = &declarations[..plan.bytes as usize];
        let declarations = (self
            .sm5_live()
            .read_declarations(cid, w[0], &plan.entry, data))
        .map_err(|_| c"invalid MOB stream-output declarations or budget")?;
        self.dx_entry_commit(cid, DxStreamOutput::TABLE, w[0], &plan.entry)?;
        self.sm5_live().commit_declarations(declarations);
        Ok(())
    }
}
