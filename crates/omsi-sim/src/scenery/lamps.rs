//! The scripts of the traffic light lamps (`ampel1.osc` & co): they turn the state of their
//! crossing's light into the `Red`/`Yellow`/`Green`/`Left`/`Light` variables the lamp's
//! meshes and coronas show, and move what they animate (a barrier arm). The traffic's view
//! sync runs them with the light programs; they are owned here, one per placed lamp, by
//! the key the tile loader gave it (see [`super::SceneryChange::Lamp`]).

use super::SceneryInstance;

/// A placed lamp's script.
pub struct LampScript {
    pub key: u64,
    /// The tile it belongs to (it goes when the tile is unloaded).
    pub tile: (i32, i32),
    pub inst: SceneryInstance,
}

/// The lamps' scripts, by key.
#[derive(Default)]
pub struct LampScripts {
    /// In key order.
    list: Vec<LampScript>,
}

impl LampScripts {
    /// Run `f` over all scripts with disjoint mutable access. The caller participates.
    pub fn frame_each_mut<F: Fn(&mut LampScript) + Sync>(&mut self, helpers: usize, f: F) {
        omsi_cfg::par::frame_each_chunked(&mut self.list, helpers, 8, f);
    }

    /// Whether a key selects exactly one script. Parallel lamp updates use only unique keys.
    pub fn has_unique_key(&self, key: u64) -> bool {
        let Some(index) = self.index(key) else {
            return false;
        };
        self.list
            .get(index.wrapping_sub(1))
            .is_none_or(|lamp| lamp.key != key)
            && self.list.get(index + 1).is_none_or(|lamp| lamp.key != key)
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    fn index(&self, key: u64) -> Option<usize> {
        self.list.binary_search_by_key(&key, |l| l.key).ok()
    }

    pub fn get(&self, key: u64) -> Option<&SceneryInstance> {
        self.index(key).map(|i| &self.list[i].inst)
    }

    pub fn get_mut(&mut self, key: u64) -> Option<&mut SceneryInstance> {
        self.index(key).map(|i| &mut self.list[i].inst)
    }

    pub fn push(&mut self, lamp: LampScript) {
        match self.list.last() {
            Some(l) if l.key > lamp.key => {
                let i = self.list.partition_point(|l| l.key < lamp.key);
                self.list.insert(i, lamp);
            }
            _ => self.list.push(lamp),
        }
    }

    /// The lamps of tile `key` go.
    pub fn drop_tile(&mut self, key: (i32, i32)) {
        self.list.retain(|l| l.tile != key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SimClock;
    use std::sync::Arc;

    fn lamp_script(key: u64) -> LampScript {
        LampScript {
            key,
            tile: (0, 0),
            inst: SceneryInstance::new(
                Arc::new(omsi_script::Program::default()),
                &[],
                SimClock::default(),
                &[],
            ),
        }
    }

    #[test]
    fn frame_each_mut_updates_entries_without_changing_key_order() {
        let mut scripts = LampScripts::default();
        for key in 0..128 {
            scripts.push(lamp_script(key));
        }

        let helpers = omsi_cfg::par::helpers_for(128.0, 16.0);
        scripts.frame_each_mut(helpers, |script| {
            script.tile.0 = script.key as i32;
        });

        assert!(scripts.list.iter().enumerate().all(|(index, script)| {
            script.key == index as u64 && script.tile == (index as i32, 0)
        }));
    }

    #[test]
    fn duplicate_keys_are_not_considered_unique() {
        let mut scripts = LampScripts::default();
        scripts.push(lamp_script(7));
        scripts.push(lamp_script(7));
        scripts.push(lamp_script(8));

        assert!(!scripts.has_unique_key(7));
        assert!(scripts.has_unique_key(8));
        assert!(!scripts.has_unique_key(9));
    }
}
