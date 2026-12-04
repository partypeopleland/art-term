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

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn permutation_rejects_stale_expected_order() {
        let current = ids(&["a", "b"]);
        // expected must equal the live order exactly — any drift is a
        // concurrent-edit signal, not a reorder request.
        for expected in [ids(&["b", "a"]), ids(&["a"]), ids(&["a", "b", "c"])] {
            assert_eq!(
                permutation(&current, &expected, &ids(&["a", "b"])),
                Err(ApiError::StateChanged)
            );
        }
    }

    #[test]
    fn permutation_rejects_mismatched_duplicate_or_unknown_desired() {
        let current = ids(&["a", "b", "c"]);
        for desired in [
            ids(&["a", "b"]),           // shorter than current
            ids(&["a", "b", "c", "d"]), // longer than current
            ids(&["a", "a", "c"]),      // duplicate
            ids(&["a", "b", "x"]),      // unknown id
            ids(&["a", "b", "a"]),      // duplicate of a known id
        ] {
            assert_eq!(
                permutation(&current, &current, &desired),
                Err(ApiError::Protocol),
                "accepted {desired:?}"
            );
        }
    }

    #[test]
    fn permutation_maps_desired_order_to_current_indexes() {
        let current = ids(&["a", "b", "c"]);
        // Reversing and rotating both resolve to positions in `current`,
        // so callers can reorder records without id lookups per slot.
        assert_eq!(
            permutation(&current, &current, &ids(&["c", "b", "a"])).unwrap(),
            vec![2, 1, 0]
        );
        assert_eq!(
            permutation(&current, &current, &ids(&["b", "c", "a"])).unwrap(),
            vec![1, 2, 0]
        );
        // Identity order is a valid no-op permutation.
        assert_eq!(
            permutation(&current, &current, &current).unwrap(),
            vec![0, 1, 2]
        );
    }
}
