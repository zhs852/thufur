//! A ring of queries whose results come back as the submissions that ran
//! them complete.
use ash::vk;
use std::collections::VecDeque;

/// A query by its pool and its index there.
pub type Query = (vk::QueryPool, u32);

/// Queries, each counting for an owner. Entries without a query mark a
/// place among them. The host resets them, as commands could only outside a
/// rendering.
pub struct Pool<T> {
    pool: vk::QueryPool,
    count: u32,
    entries: VecDeque<(T, bool)>,
    /// The queries in `entries`, and the index the next one takes.
    held: u32,
    next: u32,
    /// The value of each submission in flight and its entries, if any, then
    /// the entries of the commands being recorded.
    sealed: VecDeque<(u64, usize)>,
    open: usize,
}

/// What an entry came to once its submission completed.
pub enum Outcome<R> {
    Counted(R),
    /// The submission or the read failed.
    Failed,
    Mark,
}

impl<T> Pool<T> {
    pub fn new(
        device: &ash::Device,
        kind: vk::QueryType,
        statistics: vk::QueryPipelineStatisticFlags,
        count: u32,
    ) -> Result<Self, vk::Result> {
        let info = vk::QueryPoolCreateInfo::default()
            .query_type(kind)
            .pipeline_statistics(statistics)
            .query_count(count);
        // SAFETY: The device and the create info are live.
        let pool = unsafe { device.create_query_pool(&info, None) }?;
        // SAFETY: Nothing uses the new pool's queries.
        unsafe { device.reset_query_pool(pool, 0, count) };
        Ok(Self {
            pool,
            count,
            entries: VecDeque::new(),
            held: 0,
            next: 0,
            sealed: VecDeque::new(),
            open: 0,
        })
    }

    pub fn destroy(&self, device: &ash::Device) {
        // SAFETY: The GPU is idle.
        unsafe { device.destroy_query_pool(self.pool, None) };
    }

    pub fn room(&self, queries: u32) -> bool {
        self.held + queries <= self.count
    }

    /// A query for the commands being recorded, which `room` promised.
    pub fn push(&mut self, owner: T) -> Query {
        assert!(self.room(1), "a draw makes room for its queries first");
        let index = self.next;
        self.next = (self.next + 1) % self.count;
        self.held += 1;
        self.entries.push_back((owner, true));
        self.open += 1;
        (self.pool, index)
    }

    /// Takes back the last query, which nothing recorded.
    pub fn pop(&mut self) {
        self.entries.pop_back();
        self.next = (self.next + self.count - 1) % self.count;
        self.held -= 1;
        self.open -= 1;
    }

    /// Marks the place after every query so far, handing the owner back if
    /// there is none.
    pub fn mark(&mut self, owner: T) -> Option<T> {
        match self.sealed.back_mut() {
            _ if self.open != 0 => self.open += 1,
            Some((_, entries)) => *entries += 1,
            None => return Some(owner),
        }
        self.entries.push_back((owner, false));
        None
    }

    /// The commands recorded so far were submitted, to signal `value`.
    pub fn seal(&mut self, value: u64) {
        if self.open != 0 {
            self.sealed
                .push_back((value, std::mem::take(&mut self.open)));
        }
    }

    /// The entries of the submissions up to `reached`, which completed if
    /// they `ran`.
    pub fn collect<R: Copy + Default>(
        &mut self,
        device: &ash::Device,
        reached: u64,
        ran: bool,
    ) -> Vec<(T, Outcome<R>)> {
        let done = self.sealed.partition_point(|&(value, _)| value <= reached);
        let entries: usize = self.sealed.drain(..done).map(|(_, entries)| entries).sum();
        let entries: Vec<_> = self.entries.drain(..entries).collect();
        let queries = entries.iter().filter(|(_, query)| *query).count() as u32;
        let mut results = vec![R::default(); queries as usize];
        let first = (self.next + self.count - self.held) % self.count;
        self.held -= queries;
        let (head, tail) = results.split_at_mut(queries.min(self.count - first) as usize);
        let ranges = [(first, head.len() as u32), (0, tail.len() as u32)];
        let read = ran
            && [(first, head), (0, tail)].into_iter().all(|(first, part)| {
                let flags = vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT;
                // SAFETY: The completed submissions ended the queries, and
                // each result is a run of 64-bit values.
                part.is_empty()
                    || unsafe { device.get_query_pool_results(self.pool, first, part, flags) }
                        .is_ok()
            });
        for (first, count) in ranges.into_iter().filter(|&(_, count)| count != 0) {
            // SAFETY: The submissions that used the queries completed.
            unsafe { device.reset_query_pool(self.pool, first, count) };
        }
        let mut results = results.into_iter();
        entries
            .into_iter()
            .map(|(owner, query)| {
                let outcome = match query.then(|| results.next()).flatten() {
                    Some(result) if read => Outcome::Counted(result),
                    Some(_) => Outcome::Failed,
                    None => Outcome::Mark,
                };
                (owner, outcome)
            })
            .collect()
    }
}
