use super::*;

#[test]
fn node_receipts_preparers_and_retirement_are_independent() {
    let mut render = Storage::new(Node::Render);
    let mut copy = Storage::new(Node::Copy);
    let a = render.reserve(u32::MAX, 2, 1).unwrap();
    let b = copy.reserve(0, 3, 1).unwrap();
    assert_eq!(a.ticket, b.ticket);
    assert_ne!(a, b);
    assert_eq!(render.check(b), Err(IntakeError::Canceled));
    assert_eq!(copy.prepare_reserved(a).err(), Some(IntakeError::Canceled));
    assert!(!copy.withdraw(a));
    let p = render.prepare_reserved(a).unwrap().unwrap();
    let q = copy.prepare_reserved(b).unwrap().unwrap();
    assert!(render.ready(&p) && copy.ready(&q));
    assert!(!render.ready(&q) && !copy.ready(&p));
    render.enqueue(&p, Descriptor::default(), 0);
    copy.enqueue(&q, Descriptor::default(), 0);
    assert_eq!(render.next().unwrap().descriptor.os_id, u32::MAX);
    assert_eq!(copy.next().unwrap().descriptor.os_id, 0);
    render.finish(p);
    copy.finish(q);
    render.published(a.ticket, 3);
    copy.published(b.ticket, 5);
    copy.retire(5, |_, _| {});
    assert_eq!(render.completed_order(), 0);
    assert_eq!(copy.completed_order(), b.ticket);
    render.retire(3, |_, _| {});
    assert_eq!(render.completed_order(), a.ticket);
}

fn enqueue(s: &mut Storage, internal: bool, os_id: u32) -> (usize, u64) {
    let p = if internal {
        s.begin_internal()
    } else {
        s.begin()
    }
    .unwrap();
    let slot = p.slot();
    let ticket = s.enqueue(
        &p,
        Descriptor {
            os_id,
            context: 2,
            address: 4096,
            bytes: 32,
            ..Descriptor::default()
        },
        73,
    );
    s.finish(p);
    (slot, ticket)
}

#[test]
fn busy_publication_keeps_intake_order_and_os_identity() {
    let mut s = Storage::new(Node::Render);
    let (first, a) = enqueue(&mut s, false, u32::MAX);
    let (_, b) = enqueue(&mut s, false, 0);
    let ready = s.next().unwrap();
    assert_eq!((ready.slot, ready.ticket, ready.process), (first, a, 73));
    assert!(!ready.internal);
    assert_eq!(ready.descriptor.os_id, u32::MAX);
    assert_eq!(s.next(), Some(ready));
    assert_eq!((s.accepted_pending(), s.completed_order()), (2, 0));
    let preparation = s.begin().unwrap();
    assert!(s.invalidate());
    assert!(!s.ready(&preparation));
    assert_eq!(s.next(), Some(ready));
    s.finish(preparation);
    s.published(a, 41);
    assert_eq!(s.next().unwrap().ticket, b);
    s.retire(41, |_, _| {});
    assert_eq!((s.accepted_pending(), s.completed_order()), (1, a));
    assert_eq!(s.last_submitted_os(), 0);
    s.published(b, 42);
    s.retire(42, |_, _| {});
    assert_eq!((s.accepted_pending(), s.completed_order()), (0, b));
    enqueue(&mut s, true, 99);
    assert_eq!(s.last_submitted_os(), 0);
}

#[test]
fn preemption_and_reset_discard_waiting_work_without_completing_it() {
    let mut s = Storage::new(Node::Render);
    let (published, a) = enqueue(&mut s, false, 41);
    s.published(a, 7);
    let (waiting, b) = enqueue(&mut s, true, 0);
    let p = s.begin().unwrap();
    s.suspend();
    assert!(s.slots[published].quarantine && s.slots[waiting].quarantine);
    assert!(!s.preempt());
    assert!(s.slots[published].quarantine && s.slots[waiting].quarantine);
    assert!(s.begin_internal().is_none());
    assert!(!s.ready(&p));
    s.finish(p);
    assert!(s.preempt());
    assert!(!s.slots[published].quarantine && !s.slots[waiting].quarantine);
    assert_eq!((s.accepted_pending(), s.completed_order()), (0, 0));
    assert!(s.next().is_none());
    let (_, c) = enqueue(&mut s, false, 42);
    assert!(c > b);
    s.published(c, 8);
    s.retire(8, |_, _| {});
    let (published, d) = enqueue(&mut s, false, 43);
    s.published(d, 9);
    let (waiting, _) = enqueue(&mut s, true, 0);
    let p = s.begin().unwrap();
    s.suspend();
    assert_eq!((s.accepted_pending(), s.completed_order()), (0, c));
    assert_eq!(s.last_submitted_os(), 43);
    assert!(s.next().is_none());
    assert!(s.slots[published].quarantine && s.slots[waiting].quarantine);
    s.idle();
    assert!(!s.ready(&p));
    s.finish(p);
    let p = s.begin().unwrap();
    s.finish(p);
}
