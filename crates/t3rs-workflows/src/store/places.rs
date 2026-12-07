//! Places in named pools, which bound how many runs do something at once.
//!
//! A place is asked for (`Queued`), given (`Held`), given up when its run pauses (`Away`), wanted
//! back when the run resumes (`Returning`) and given back (`Back`) until the resume reaches the
//! engine. A resumed run takes back everything it gave up at once, ahead of anyone queued.

use std::collections::{HashMap, HashSet};

use super::{State, WorkflowStore};
use crate::model::*;

#[derive(Debug, Clone, PartialEq)]
pub struct PlaceAsked {
    /// Whether the place asked for is held now.
    pub held: bool,
    /// Other places the same look gave out.
    pub given: Vec<PlaceRow>,
}

/// Gives out every place there is room for. A given place is returned in the state it was given
/// from: `Queued` for a queued step let in, `Returning` for one a resumed run took back.
fn give(state: &mut State) -> Vec<PlaceRow> {
    let paused: HashSet<String> = state
        .runs
        .values()
        .filter(|run| run.status == WorkflowRunStatus::Paused)
        .map(|run| run.run_id.clone())
        .collect();
    let mut places: Vec<PlaceRow> = state.places.clone();
    places.sort_by_key(|place| place.seq);

    // How many are inside each pool, and the smallest size anyone inside asked for.
    let mut inside: HashMap<String, (u32, u32)> = HashMap::new();
    fn room(inside: &HashMap<String, (u32, u32)>, pool: &str, n: u32, limit: u32) -> bool {
        let (held, smallest) = inside.get(pool).copied().unwrap_or((0, u32::MAX));
        held + n <= smallest.min(limit)
    }
    fn enter(inside: &mut HashMap<String, (u32, u32)>, pool: &str, n: u32, limit: u32) {
        let (held, smallest) = inside.get(pool).copied().unwrap_or((0, u32::MAX));
        inside.insert(pool.to_owned(), (held + n, smallest.min(limit)));
    }

    // The places each resumed run waits to take back, runs in the order they first asked.
    let mut returning: Vec<(String, Vec<PlaceRow>)> = Vec::new();
    for place in &places {
        if matches!(place.state, PlaceState::Held | PlaceState::Back) {
            enter(&mut inside, &place.pool, 1, place.size);
        }
        if place.state != PlaceState::Returning || paused.contains(&place.run_id) {
            continue;
        }
        match returning
            .iter_mut()
            .find(|(run_id, _)| *run_id == place.run_id)
        {
            Some((_, back)) => back.push(place.clone()),
            None => returning.push((place.run_id.clone(), vec![place.clone()])),
        }
    }

    let mut given: Vec<PlaceRow> = Vec::new();
    // Pools without room for a resumed run or a queued request, which let nobody behind in.
    let mut closed: HashSet<String> = HashSet::new();
    let mut still_returning: HashSet<String> = HashSet::new();
    for (run_id, back) in returning {
        let mut wants: Vec<(String, u32, u32)> = Vec::new();
        for place in &back {
            match wants.iter_mut().find(|(pool, _, _)| *pool == place.pool) {
                Some((_, n, limit)) => {
                    *n += 1;
                    *limit = (*limit).min(place.size);
                }
                None => wants.push((place.pool.clone(), 1, place.size)),
            }
        }
        let short: Vec<&String> = wants
            .iter()
            .filter(|(pool, n, limit)| !room(&inside, pool, *n, *limit))
            .map(|(pool, _, _)| pool)
            .collect();
        if short.is_empty() && wants.iter().all(|(pool, _, _)| !closed.contains(pool)) {
            for (pool, n, limit) in &wants {
                enter(&mut inside, pool, *n, *limit);
            }
            given.extend(back);
            continue;
        }
        closed.extend(short.into_iter().cloned());
        still_returning.insert(run_id);
    }
    for place in &places {
        if place.state != PlaceState::Queued || paused.contains(&place.run_id) {
            continue;
        }
        // Its run waits to come back, and would hold this place without going on.
        if still_returning.contains(&place.run_id) || closed.contains(&place.pool) {
            continue;
        }
        if !room(&inside, &place.pool, 1, place.size) {
            closed.insert(place.pool.clone());
            continue;
        }
        enter(&mut inside, &place.pool, 1, place.size);
        given.push(place.clone());
    }
    for place in &given {
        if let Some(row) = state.places.iter_mut().find(|row| row.seq == place.seq) {
            row.state = if place.state == PlaceState::Returning {
                PlaceState::Back
            } else {
                PlaceState::Held
            };
        }
    }
    given
}

impl WorkflowStore {
    /// Queues a step for a place, and gives out what there is room for.
    pub fn place_asked(&self, run_id: &str, name: &str, pool: &str, size: u32) -> PlaceAsked {
        let asked = {
            let mut state = self.lock();
            let live = state
                .runs
                .get(run_id)
                .is_some_and(|run| run.ended_at.is_none());
            let has = state
                .places
                .iter()
                .any(|place| place.run_id == run_id && place.name == name);
            if live && !has {
                let seq = state.next_seq();
                state.places.push(PlaceRow {
                    seq,
                    pool: pool.to_owned(),
                    size,
                    run_id: run_id.to_owned(),
                    name: name.to_owned(),
                    state: PlaceState::Queued,
                });
            }
            let given = give(&mut state);
            // Read back, so asking again after a crash knows a place it was already given.
            let held = state.places.iter().any(|place| {
                place.run_id == run_id
                    && place.name == name
                    && matches!(place.state, PlaceState::Held | PlaceState::Back)
            });
            PlaceAsked {
                held,
                given: given
                    .into_iter()
                    .filter(|other| other.run_id != run_id || other.name != name)
                    .collect(),
            }
        };
        self.changed(run_id);
        asked
    }

    pub fn place_left(&self, run_id: &str, name: &str) {
        self.lock()
            .places
            .retain(|place| !(place.run_id == run_id && place.name == name));
        self.changed(run_id);
    }

    /// A resumed run asks for the places its pause gave up. True when it has any to wait for.
    pub fn places_back(&self, run_id: &str) -> bool {
        let at = self.now();
        let back = {
            let mut state = self.lock();
            let mut first = None;
            for place in state
                .places
                .iter_mut()
                .filter(|place| place.run_id == run_id)
            {
                if place.state == PlaceState::Away {
                    place.state = PlaceState::Returning;
                    first.get_or_insert_with(|| place.pool.clone());
                }
            }
            if let (Some(pool), Some(run)) = (&first, state.runs.get_mut(run_id)) {
                if run.ended_at.is_none() && run.status != WorkflowRunStatus::Paused {
                    run.status = WorkflowRunStatus::Waiting;
                    run.detail = Some(format!("queue {pool}"));
                    run.updated_at = at;
                }
            }
            first.is_some()
        };
        self.changed(run_id);
        back
    }

    pub fn places_returning(&self, run_id: &str) -> bool {
        self.lock()
            .places
            .iter()
            .any(|place| place.run_id == run_id && place.state == PlaceState::Returning)
    }

    pub fn places_pending(&self, run_id: &str) -> bool {
        self.lock().places.iter().any(|place| {
            place.run_id == run_id
                && matches!(place.state, PlaceState::Returning | PlaceState::Back)
        })
    }

    pub fn places_given(&self) -> Vec<PlaceRow> {
        let given = give(&mut self.lock());
        for place in &given {
            self.changed(&place.run_id);
        }
        given
    }

    /// Places given whose wake a crash may have swallowed, in the state they were given from.
    pub fn places_unwoken(&self) -> Vec<PlaceRow> {
        let state = self.lock();
        state
            .places
            .iter()
            .filter_map(|place| match place.state {
                PlaceState::Held => state
                    .waits
                    .iter()
                    .any(|wait| {
                        wait.run_id == place.run_id
                            && wait.name == place.name
                            && wait.signalled_at.is_none()
                    })
                    .then(|| PlaceRow {
                        state: PlaceState::Queued,
                        ..place.clone()
                    }),
                PlaceState::Back => Some(PlaceRow {
                    state: PlaceState::Returning,
                    ..place.clone()
                }),
                _ => None,
            })
            .collect()
    }

    /// Whether a step queues for a place: only its pool lets it in, never a signal.
    pub fn queues_for_place(&self, run_id: &str, name: &str) -> bool {
        self.lock().steps.iter().any(|step| {
            step.run_id == run_id && step.name == name && step.kind == WorkflowStepKind::Queue
        })
    }

    /// How many are ahead of a queued step, counting only runs that are not paused.
    pub(crate) fn ahead_of(state: &State, run_id: &str, name: &str) -> u32 {
        let Some(me) = state
            .places
            .iter()
            .find(|place| place.run_id == run_id && place.name == name)
        else {
            return 0;
        };
        let first_returning = |run: &str| {
            state
                .places
                .iter()
                .filter(|place| place.run_id == run && place.state == PlaceState::Returning)
                .map(|place| place.seq)
                .min()
        };
        state
            .places
            .iter()
            .filter(|other| other.pool == me.pool)
            .filter(|other| {
                state
                    .runs
                    .get(&other.run_id)
                    .is_some_and(|run| run.status != WorkflowRunStatus::Paused)
            })
            .filter(|other| match (other.state, me.state) {
                (PlaceState::Returning, PlaceState::Queued) => true,
                (PlaceState::Returning, PlaceState::Returning) => {
                    other.run_id != me.run_id
                        && first_returning(&other.run_id) < first_returning(&me.run_id)
                }
                (PlaceState::Queued, PlaceState::Queued) => other.seq < me.seq,
                _ => false,
            })
            .count() as u32
    }
}
