//! Coarse front-to-back ordering within independent opaque pipeline runs.
//! Draw counts, instance ranges and the authored render phases are unchanged.

use super::*;

/// A depth band rather than exact distance avoids continuous reordering as the camera moves.
const BAND_METRES: f32 = 32.0;

pub(super) struct DepthBands(Vec<u32>);

impl DepthBands {
    pub(super) fn new(scene: &Scene, visible: &[(usize, f32, bool)]) -> Self {
        if !omsi_cfg::flags::OMSI_OPAQUE_DEPTH_SORT.is_set()
            || omsi_cfg::flags::OMSI_NO_OPAQUE_DEPTH_SORT.is_set()
        {
            return Self(Vec::new());
        }
        let mut max_entry = 0usize;
        for &(i, _, _) in visible {
            let inst = &scene.instances[i];
            if inst.ordered
                || inst.surface
                || inst.presurface
                || inst.decal
                || inst.surface_bias
                || inst.ground_layer
            {
                continue;
            }
            for &(_, _, slot) in &scene.meshes[inst.mesh].ranges {
                max_entry = max_entry.max((inst.base + slot) as usize + 1);
            }
        }
        if max_entry == 0 {
            return Self(Vec::new());
        }
        let mut bands = vec![u32::MAX; max_entry];
        for &(i, z, inside) in visible {
            let inst = &scene.instances[i];
            if inst.ordered
                || inst.surface
                || inst.presurface
                || inst.decal
                || inst.surface_bias
                || inst.ground_layer
            {
                continue;
            }
            let band = if inside {
                0
            } else {
                (z.max(0.0) / BAND_METRES) as u32
            };
            for &(_, _, slot) in &scene.meshes[inst.mesh].ranges {
                bands[(inst.base + slot) as usize] = band;
            }
        }
        Self(bands)
    }

    fn band(&self, list: &[u32], batch: &Batch) -> Option<u32> {
        list.get(batch.instances.start as usize..batch.instances.end as usize)?
            .iter()
            .try_fold(u32::MAX, |near, &entry| {
                let b = *self.0.get(entry as usize)?;
                (b != u32::MAX).then(|| near.min(b))
            })
    }

    pub(super) fn reorder(&self, list: &[u32], batches: &mut [Batch], depth_only: bool) {
        // Preserve material locality in the colour pass. Cross-material depth sorting
        // can increase bind-group changes and texture-cache churn.
        if self.0.is_empty() {
            return;
        }
        let same_run = |a: &Batch, b: &Batch| {
            let same_material = a.material == b.material;
            a.pipe == b.pipe && (depth_only || same_material)
        };
        for run in batches.chunk_by_mut(same_run) {
            let pipe = run[0].pipe;
            let opaque = if depth_only {
                pipe < 2
            } else {
                pipe_kind(pipe) == PIPE_OPAQUE && pipe & 1 == 0
            };
            if !opaque || run.len() < 2 {
                continue;
            }
            // Ineligible batches are barriers: never move unrelated geometry across them.
            let mut start = 0;
            while start < run.len() {
                if self.band(list, &run[start]).is_none() {
                    start += 1;
                    continue;
                }
                let mut end = start + 1;
                while end < run.len() && self.band(list, &run[end]).is_some() {
                    end += 1;
                }
                if end - start > 1 {
                    run[start..end].sort_by_cached_key(|b| self.band(list, b));
                }
                start = end;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(pipe: u8, i: u32) -> Batch {
        Batch {
            pipe,
            mesh: i,
            first: 0,
            count: 3,
            material: 0,
            instances: i..i + 1,
        }
    }

    #[test]
    fn opaque_colour_order_preserves_material_runs() {
        let bands = DepthBands(vec![8, 4, 1, 0]);
        let mut batches = [batch(0, 0), batch(0, 1), batch(0, 2), batch(0, 3)];
        batches[2].material = 1;
        batches[3].material = 1;
        bands.reorder(&[0, 1, 2, 3], &mut batches, false);
        let order = batches.map(|b| (b.material, b.mesh));
        assert_eq!(order, [(0, 1), (0, 0), (1, 3), (1, 2)]);
    }

    #[test]
    fn opaque_order_respects_barriers_and_pipeline_runs() {
        let bands = DepthBands(vec![5, 1, u32::MAX, 4, 0, 1]);
        let mut batches = [
            batch(0, 0),
            batch(0, 1),
            batch(0, 2),
            batch(0, 3),
            batch(0, 4),
            batch(PIPE_ALPHA_TEST * 16, 5),
        ];
        bands.reorder(&[0, 1, 2, 3, 4, 5], &mut batches, false);
        assert_eq!(batches.map(|b| b.mesh), [1, 0, 2, 4, 3, 5]);
    }
}
