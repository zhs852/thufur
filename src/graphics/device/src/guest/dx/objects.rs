use crate::base::*;
use crate::guest::wire::*;
use thufur_svga::{
    guest::dx_object,
    stream::{self, Declaration, Descriptor, Layout},
};

const STREAM_OUTPUT: u32 = DxStreamOutput::TABLE;
const UAV_TABLE: u32 = DxUav::TABLE;

fn inline_layout(entry: Option<&DxStreamOutput>) -> R<Layout> {
    let Some(entry) = entry.filter(|entry| entry.mob == u32::MAX && entry.native == 0) else {
        return Err(c"DX inline stream-output declaration is not defined");
    };
    stream::layout(Descriptor {
        count: entry.count,
        declarations: entry
            .declarations
            .map(|[slot, register, mask, stream]| Declaration {
                slot,
                register,
                mask,
                stream,
            }),
        strides: entry.strides,
        raster: entry.rasterized_stream,
    })
}

fn sm5_view(kind: u32, defined: &[u8]) -> bool {
    if kind == UAV_TABLE {
        return true;
    }
    let view = DxView::read(defined);
    kind == DxResourceView::TABLE && view.is_buffer() && matches!(view.format, 0 | 75)
}

impl State {
    pub fn dx_object_command(&mut self, cmd: u32, w: &[u32]) -> R {
        let cid = self.selected_dx();
        trace_vmware_3d_context_request(cmd, cid);
        let plan = Box::new(dx_object(cmd, w)?);
        let (kind, id) = (plan.kind, plan.id);
        let defined = &plan.entry[..plan.bytes as usize];
        let define = !defined.is_empty();
        if (define || kind == UAV_TABLE) && sm5_view(kind, &plan.entry) && !self.native() {
            return Err(c"SM5 views require the native extension");
        }
        if kind == STREAM_OUTPUT && define {
            let entry = DxStreamOutput::read(defined);
            let native = entry.native != 0 || inline_layout(Some(&entry))?.native;
            if native && !self.native() {
                return Err(c"SM5 stream output requires the native extension");
            }
        }
        if !self.dx_exists(cid) {
            return Err(c"DX object ID is outside its selected context table");
        }
        let size = plan.bytes as usize;
        let live = self.dx_entry_bytes(cid, kind, id).map(|entry| {
            let held = if define {
                &entry[..size.min(entry.len())]
            } else {
                entry
            };
            held.iter().any(|&byte| byte != 0)
        });
        let Some(live) = live else {
            return Err(c"DX object ID is outside its selected context table");
        };
        let view = kind <= DxResourceView::TABLE || kind == UAV_TABLE;
        if view
            && define
            && self
                .surface_lookup(DxView::read(defined).resource)
                .is_none()
        {
            return Err(c"DX view requires a defined resource");
        }
        if live == define {
            return Err(c"invalid DX context object lifetime");
        }
        self.dx_entry_commit(cid, kind, id, &plan.entry)?;
        if kind == STREAM_OUTPUT
            && !define
            && let Some(sm5) = self.sm5_mut()
        {
            sm5.remove_declarations(cid, id);
        }
        if kind == UAV_TABLE
            && let Some(sm5) = self.sm5_mut()
        {
            sm5.remove_counter(cid, id);
        }
        if kind == DxResourceView::TABLE && !define {
            self.dx_sample_view_destroy(cid, id);
        }
        Ok(())
    }

    pub fn dx_stream_layout(&mut self, cid: u32, id: u32) -> R<Layout> {
        let entry = self.dx_entry::<DxStreamOutput>(cid, id);
        match entry {
            Some(entry) if entry.native != 0 => match self.sm5() {
                Some(sm5) => sm5.stream_layout(cid, id, entry.bytes()),
                None => Err(c"MOB stream-output declarations are not resident"),
            },
            entry => inline_layout(entry.as_ref()),
        }
    }
}
