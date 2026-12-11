use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};

use pumpkin_util::math::position::BlockPos;
use rustc_hash::FxHashSet;

use crate::tick::{MAX_TICK_DELAY, OrderedTick, ScheduledTick};

pub struct ChunkTickScheduler<T> {
    inner: Mutex<Option<Box<ChunkTickSchedulerInner<T>>>>,
    offset: AtomicUsize,
}

struct ChunkTickSchedulerInner<T> {
    tick_queue: [Vec<OrderedTick<T>>; MAX_TICK_DELAY],
    queued_ticks: FxHashSet<(BlockPos, T)>,
}

impl<'a, T: std::hash::Hash + Eq> ChunkTickScheduler<&'a T> {
    pub fn step_tick(&self) -> Vec<OrderedTick<&'a T>> {
        // Atomic update for the offset
        let current_offset = self.offset.fetch_add(1, Ordering::SeqCst) % MAX_TICK_DELAY;
        let next_offset = (current_offset + 1) % MAX_TICK_DELAY;
        self.offset.store(next_offset, Ordering::SeqCst);

        let mut inner_guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(inner) = inner_guard.as_mut() else {
            return Vec::new();
        };

        let res = std::mem::take(&mut inner.tick_queue[current_offset]);

        if !res.is_empty() {
            for next_tick in &res {
                inner
                    .queued_ticks
                    .remove(&(next_tick.position, next_tick.value));
            }
            if inner.queued_ticks.is_empty() {
                *inner_guard = None;
            }
        }
        res
    }

    pub fn schedule_tick(&self, tick: &ScheduledTick<&'a T>, sub_tick_order: u64) {
        let offset = self.offset.load(Ordering::SeqCst);
        let mut inner_guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let inner = inner_guard.get_or_insert_with(|| {
            Box::new(ChunkTickSchedulerInner {
                tick_queue: std::array::from_fn(|_| Vec::new()),
                queued_ticks: FxHashSet::default(),
            })
        });

        if inner.queued_ticks.insert((tick.position, tick.value)) {
            // The next step takes slot `offset`. Vanilla `LevelAccessor.createTick` triggers at
            // `gameTime + delay` and the game time advances before the ticks run, so delay 1
            // runs on the next step, and so does delay 0.
            let index = (offset + usize::from(tick.delay.max(1)) - 1) % MAX_TICK_DELAY;

            inner.tick_queue[index].push(OrderedTick {
                priority: tick.priority,
                sub_tick_order,
                position: tick.position,
                value: tick.value,
            });
        }
    }

    pub fn is_scheduled(&self, pos: BlockPos, value: &T) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|inner| inner.queued_ticks.contains(&(pos, value)))
    }

    pub fn clear_area(&self, min: &BlockPos, max: &BlockPos) {
        let mut inner_guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(inner) = inner_guard.as_mut() else {
            return;
        };

        let contains = |position: &BlockPos| {
            position.0.x >= min.0.x
                && position.0.x < max.0.x
                && position.0.y >= min.0.y
                && position.0.y < max.0.y
                && position.0.z >= min.0.z
                && position.0.z < max.0.z
        };

        for queue in &mut inner.tick_queue {
            queue.retain(|tick| !contains(&tick.position));
        }
        inner
            .queued_ticks
            .retain(|(position, _)| !contains(position));
        let became_empty = inner.queued_ticks.is_empty();

        if became_empty {
            *inner_guard = None;
        }
    }

    pub fn has_ticks(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|inner| !inner.queued_ticks.is_empty())
    }

    #[must_use]
    pub fn to_vec(&self) -> Vec<ScheduledTick<&'a T>> {
        let offset = self.offset.load(Ordering::SeqCst);
        let inner_guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(inner) = inner_guard.as_ref() else {
            return Vec::new();
        };

        let mut res = Vec::new();

        for delay in 1..=u8::MAX {
            let index = (offset + usize::from(delay) - 1) % MAX_TICK_DELAY;
            res.extend(inner.tick_queue[index].iter().map(|x| ScheduledTick {
                delay,
                priority: x.priority,
                position: x.position,
                value: x.value,
            }));
        }
        res
    }
}

impl<'a, T: std::hash::Hash + Eq + 'static> FromIterator<ScheduledTick<&'a T>>
    for ChunkTickScheduler<&'a T>
{
    fn from_iter<I: IntoIterator<Item = ScheduledTick<&'a T>>>(iter: I) -> Self {
        let scheduler = Self::default();
        let iter = iter.into_iter();

        let (lower, _) = iter.size_hint();
        if lower > 0 {
            let mut inner_guard = scheduler
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let inner = inner_guard.get_or_insert_with(|| {
                Box::new(ChunkTickSchedulerInner {
                    tick_queue: std::array::from_fn(|_| Vec::new()),
                    queued_ticks: FxHashSet::default(),
                })
            });
            inner.queued_ticks.reserve(lower);
        }

        for tick in iter {
            scheduler.schedule_tick(&tick, 0);
        }
        scheduler
    }
}

impl<T> Default for ChunkTickScheduler<T> {
    fn default() -> Self {
        Self {
            inner: Mutex::new(None),
            offset: AtomicUsize::new(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use pumpkin_data::Block;
    use pumpkin_util::math::position::BlockPos;

    use super::ChunkTickScheduler;
    use crate::tick::{MAX_TICK_DELAY, ScheduledTick, TickPriority};

    fn lamp_tick(delay: u8) -> ScheduledTick<&'static Block> {
        ScheduledTick {
            delay,
            priority: TickPriority::Normal,
            position: BlockPos::new(0, 0, 0),
            value: &Block::REDSTONE_LAMP,
        }
    }

    /// The number of the step that runs the tick, counting from the next step.
    fn steps_until_run(scheduler: &ChunkTickScheduler<&'static Block>) -> Option<usize> {
        (1..=MAX_TICK_DELAY).find(|_| !scheduler.step_tick().is_empty())
    }

    /// Vanilla `LevelAccessor.createTick` triggers at `gameTime + delay`, and `ServerLevel.tick`
    /// advances the game time before it runs the ticks due at it. So a tick runs `delay` steps
    /// later, both when it is scheduled between two steps and when a tick of this step schedules
    /// it. A delay of 0 runs on the next step.
    #[test]
    fn a_tick_runs_after_its_delay_in_game_ticks() {
        for (delay, expected) in [(0, 1), (1, 1), (2, 2), (5, 5), (u8::MAX, 255)] {
            let between_steps = ChunkTickScheduler::default();
            between_steps.schedule_tick(&lamp_tick(delay), 0);
            assert_eq!(
                steps_until_run(&between_steps),
                Some(expected),
                "delay {delay}"
            );

            let in_a_step = ChunkTickScheduler::default();
            in_a_step.step_tick();
            in_a_step.schedule_tick(&lamp_tick(delay), 0);
            assert_eq!(steps_until_run(&in_a_step), Some(expected), "delay {delay}");
        }
    }

    /// Vanilla `ScheduledTick.toSavedTick` saves `triggerTick - gameTime`, so a saved and loaded
    /// tick runs at the same game time as one that stayed loaded.
    #[test]
    fn a_saved_tick_keeps_its_remaining_delay() {
        let scheduler = ChunkTickScheduler::default();
        scheduler.schedule_tick(&lamp_tick(5), 0);
        scheduler.step_tick();
        scheduler.step_tick();

        let saved = scheduler.to_vec();
        let delays: Vec<_> = saved.iter().map(|tick| tick.delay).collect();
        assert_eq!(delays, [3]);

        let loaded: ChunkTickScheduler<_> = saved.into_iter().collect();
        assert_eq!(steps_until_run(&loaded), Some(3));
        assert_eq!(steps_until_run(&scheduler), Some(3));
    }
}
