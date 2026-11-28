use super::{HostStore, MAX_HOSTS};
use crate::{
    model::{Category, ConnectionKind},
    openab::api::ApiError,
};

fn permutation(
    current: &[String],
    expected: &[String],
    desired: &[String],
) -> Result<Vec<usize>, ApiError> {
    if current != expected {
        return Err(ApiError::StateChanged);
    }
    let unique: std::collections::HashSet<_> = desired.iter().collect();
    if desired.len() != current.len() || unique.len() != desired.len() {
        return Err(ApiError::Protocol);
    }
    desired
        .iter()
        .map(|id| {
            current
                .iter()
                .position(|v| v == id)
                .ok_or(ApiError::Protocol)
        })
        .collect()
}

impl HostStore {
    pub fn reorder_connections(
        &self,
        kind: ConnectionKind,
        expected_ids: &[String],
        ordered_ids: &[String],
    ) -> Result<(), ApiError> {
        if expected_ids.len() > MAX_HOSTS || ordered_ids.len() > MAX_HOSTS {
            return Err(ApiError::Capacity);
        }
        let mut state = self.state.lock().map_err(|_| ApiError::StateChanged)?;
        self.ensure_source(&state)?;
        let mut candidate = (*state).clone();
        if kind == ConnectionKind::Screen {
            let desktops = &state.desktops;
            let ids: Vec<_> = desktops.iter().map(|r| r.profile.id.clone()).collect();
            let indexes = permutation(&ids, expected_ids, ordered_ids)?;
            let reordered: Vec<_> = indexes.into_iter().map(|i| desktops[i].clone()).collect();
            if ids != ordered_ids {
                candidate.desktops = reordered;
                self.save(&mut state, candidate)?;
            }
        } else {
            let category = if kind == ConnectionKind::Agent {
                Category::Agent
            } else {
                Category::Host
            };
            let positions: Vec<_> = state
                .hosts
                .iter()
                .enumerate()
                .filter(|(_, r)| {
                    r.profile
                        .metadata
                        .as_ref()
                        .map(|m| m.category)
                        .unwrap_or(Category::Host)
                        == category
                })
                .map(|(i, _)| i)
                .collect();
            let ids: Vec<_> = positions
                .iter()
                .map(|&i| state.hosts[i].profile.id.clone())
                .collect();
            let indexes = permutation(&ids, expected_ids, ordered_ids)?;
            for (&position, source) in positions.iter().zip(indexes) {
                candidate.hosts[position] = state.hosts[positions[source]].clone();
            }
            if ids != ordered_ids {
                self.save(&mut state, candidate)?;
            }
        }
        Ok(())
    }
}
