//! Triple-screen rendering: parallel cull and batch planning across the three physical panels,
//! followed by serial centre-left-right encoding and final compositing with the shared HUD.

use super::PreparedTripleView;
use crate::*;

pub(super) const TRIPLE_VIEW_ORDER: [usize; 3] = [1, 0, 2];

impl Renderer {
    /// Three independently culled and shaded physical panels, composited into a
    /// spanning window. HUD and menu remain in window pixels and are drawn once.
    pub fn render_triple(
        &mut self,
        scene: &mut Scene,
        target: &wgpu::TextureView,
        width: u32,
        height: u32,
        camera: &Camera,
        lighting: &Lighting,
        rig: &TripleScreen,
    ) {
        self.render_triple_view(scene, target, width, height, camera, lighting, rig, true);
    }

    /// Capture all three physical screen projections, including the shared HUD.
    pub fn render_triple_to_image(
        &mut self,
        scene: &mut Scene,
        width: u32,
        height: u32,
        camera: &Camera,
        lighting: &Lighting,
        rig: &TripleScreen,
    ) -> Result<Vec<u8>> {
        self.render_image(scene, width, height, camera, lighting, Some(rig))
    }

    pub(super) fn render_triple_view(
        &mut self,
        scene: &mut Scene,
        target: &wgpu::TextureView,
        width: u32,
        height: u32,
        camera: &Camera,
        lighting: &Lighting,
        rig: &TripleScreen,
        main_view: bool,
    ) {
        if width < 3 || height == 0 || self.device_lost().is_some() {
            return;
        }
        self.temporal_forget();
        let views = rig.views(camera, width, height);
        // all three panels have the same size: they share the size-keyed targets
        let pw = panel_width(width);
        if self.targets.triple_targets.as_ref().map(|t| t.0) != Some((width, height)) {
            let targets = views
                .iter()
                .map(|v| {
                    let w = pw;
                    let texture = self.device.tracked_texture(&wgpu::TextureDescriptor {
                        label: Some("triple screen panel"),
                        size: wgpu::Extent3d {
                            width: w,
                            height,
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: self.format,
                        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                            | wgpu::TextureUsages::TEXTURE_BINDING,
                        view_formats: &[],
                    });
                    let view = texture.create_view(&Default::default());
                    // (z: where the panel starts in the window, for `fs_panel`)
                    let params = crate::pipelines::upscale::panel_params(w, height, v.viewport[0]);
                    let buf = buffer_init(
                        &self.device,
                        &self.queue,
                        Some("triple screen composite"),
                        bytemuck::cast_slice(&params),
                        wgpu::BufferUsages::UNIFORM,
                    );
                    let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("triple screen composite"),
                        layout: &self.scale.upscale_layout,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: buf.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: wgpu::BindingResource::TextureView(&view),
                            },
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: wgpu::BindingResource::Sampler(&self.sky.sky_sampler),
                            },
                        ],
                    });
                    (view, group)
                })
                .collect();
            self.targets.triple_targets = Some(((width, height), targets));
        }
        // the HUD is drawn once over the whole window, after the panels: they draw none
        // (its rect buffers are kept aside, not rebuilt each frame)
        let overlays = std::mem::take(&mut scene.overlays);
        let overlay_res = std::mem::take(&mut scene.overlay_res);
        let env_heading = self.env_heading.replace(Some(camera.yaw));
        // Stage the planning contexts in the same lead-first order as the existing
        // encoder. begin_frame remains serial; its CPU view settings are then consumed
        // by renderer-free planners while the scene is held immutable.
        let panel_targets: [wgpu::TextureView; 3] =
            std::array::from_fn(|i| self.targets.triple_targets.as_ref().unwrap().1[i].0.clone());
        let last_frame_before_planning = self.last_frame;
        let mut staged = Vec::with_capacity(3);
        for (turn, i) in TRIPLE_VIEW_ORDER.into_iter().enumerate() {
            let frame = self.prepare_triple_view(
                scene,
                &panel_targets[i],
                pw,
                height,
                &views[i].camera,
                lighting,
                true,
                None,
                Some(views[i].projection),
                turn != 0,
                main_view,
            );
            staged.push((i, frame));
        }
        // The temporary lead-view context must not consume the real frame's elapsed time.
        self.last_frame = last_frame_before_planning;

        let mut plans = self.plan_triple_views(scene, &staged);

        // Rebuild each view's mutable frame state and encode serially, still
        // centre-left-right. The staged contexts are planning inputs only.
        for (turn, i) in TRIPLE_VIEW_ORDER.into_iter().enumerate() {
            let view = self.targets.triple_targets.as_ref().unwrap().1[i].0.clone();
            let (raw_visible, visible, plan) = plans[i].take().unwrap();
            self.render_inner_planned(
                scene,
                &view,
                pw,
                height,
                &views[i].camera,
                lighting,
                true,
                None,
                Some(views[i].projection),
                turn != 0,
                main_view,
                Some(PreparedTripleView {
                    plan: Some((raw_visible, visible, plan)),
                }),
            );
        }
        self.env_heading.set(env_heading);
        scene.overlays = overlays;
        scene.overlay_res = overlay_res;
        self.prepare_overlays(scene, width, height);
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("triple screen composite"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("triple screen composite"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.scale.panel_pipeline);
            for (i, v) in views.iter().enumerate() {
                // (the right panel loses its last pixel or two at the window's edge)
                let [x, y, w, h] = v.viewport;
                pass.set_scissor_rect(x, y, w.min(width - x), h);
                pass.set_bind_group(
                    0,
                    &self.targets.triple_targets.as_ref().unwrap().1[i].1,
                    &[],
                );
                pass.draw(0..3, 0..1);
            }
            pass.set_scissor_rect(0, 0, width, height);
            pass.set_pipeline(&self.overlay_pipeline_1x);
            for (_, _, group, _) in &scene.overlay_res {
                pass.set_bind_group(0, group, &[]);
                pass.draw(0..6, 0..1);
            }
        }
        self.queue.submit(Some(encoder.finish()));
    }

    fn plan_triple_views(
        &mut self,
        scene: &Scene,
        staged: &[(usize, passes::FrameCtx<'_>)],
    ) -> [Option<(
        Vec<(usize, f32, bool)>,
        Vec<(usize, f32, bool)>,
        passes::DrawPlan,
    )>; 3] {
        let pool = self.encoding_pool.as_ref();
        let max_obj_dist = self.options.max_obj_dist;
        let min_obj_size = self.options.min_obj_size;
        let shadow_blobs = self.shadow_blobs;
        let vehicle_dirt = self.vehicle_dirt.list.borrow().iter().any(|v| v.any());
        let msaa = self.options.msaa;
        let blend_by_origin = self.blend_by_origin;
        let prepass_pipeline_eligible = self.prepass_msaa_pipelines.is_some();
        let mut states: Vec<Option<passes::CullViewState>> = self
            .history
            .triple_culling
            .iter_mut()
            .map(|history| {
                Some(passes::CullViewState {
                    drawn: std::mem::take(&mut history.drawn),
                    object_sizes: std::mem::take(&mut history.sizes),
                    object_sizes_scratch: std::mem::take(&mut history.scratch),
                })
            })
            .collect();
        let results: Vec<
            std::sync::Mutex<
                Option<(
                    Vec<(usize, f32, bool)>,
                    Vec<(usize, f32, bool)>,
                    passes::DrawPlan,
                    passes::CullViewState,
                )>,
            >,
        > = (0..3).map(|_| std::sync::Mutex::new(None)).collect();
        if let Some(pool) = pool {
            pool.scope(|scope| {
                for (task, (panel, frame)) in staged.iter().enumerate() {
                    let mut state = states[*panel].take().unwrap();
                    let cull = passes::CullViewParams {
                        frame,
                        max_obj_dist,
                        min_obj_size,
                        shadow_blobs,
                        encoding_pool: Some(pool),
                    };
                    let batch = passes::batch::DrawPlannerState {
                        vehicle_dirt,
                        encoding_pool: Some(pool),
                        msaa,
                        blend_by_origin,
                        prepass_pipeline_eligible,
                        debug_draws: frame.env.debug_draws,
                    };
                    let result = &results[task];
                    scope.spawn(move |_| {
                        let raw_visible = passes::plan_cull_view(scene, cull, &mut state);
                        let visible: Vec<_> = if frame.env.only_surfaces {
                            raw_visible
                                .iter()
                                .copied()
                                .filter(|(i, _, _)| scene.instances[*i].surface)
                                .collect()
                        } else {
                            raw_visible.clone()
                        };
                        let plan =
                            passes::batch::plan_draws(batch, scene, frame, &visible, Vec::new());
                        *result.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some((raw_visible, visible, plan, state));
                    });
                }
            });
        } else {
            for (task, (panel, frame)) in staged.iter().enumerate() {
                let mut state = states[*panel].take().unwrap();
                let cull = passes::CullViewParams {
                    frame,
                    max_obj_dist,
                    min_obj_size,
                    shadow_blobs,
                    encoding_pool: None,
                };
                let batch = passes::batch::DrawPlannerState {
                    vehicle_dirt,
                    encoding_pool: None,
                    msaa,
                    blend_by_origin,
                    prepass_pipeline_eligible,
                    debug_draws: frame.env.debug_draws,
                };
                let raw_visible = passes::plan_cull_view(scene, cull, &mut state);
                let visible: Vec<_> = if frame.env.only_surfaces {
                    raw_visible
                        .iter()
                        .copied()
                        .filter(|(i, _, _)| scene.instances[*i].surface)
                        .collect()
                } else {
                    raw_visible.clone()
                };
                let plan = passes::batch::plan_draws(batch, scene, frame, &visible, Vec::new());
                *results[task].lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((raw_visible, visible, plan, state));
            }
        }
        let mut plans: [Option<(
            Vec<(usize, f32, bool)>,
            Vec<(usize, f32, bool)>,
            passes::DrawPlan,
        )>; 3] = std::array::from_fn(|_| None);
        for (task, (panel, _)) in staged.iter().enumerate() {
            let (raw_visible, visible, plan, state) = results[task]
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .unwrap();
            let history = &mut self.history.triple_culling[*panel];
            history.drawn = state.drawn;
            history.sizes = state.object_sizes;
            history.scratch = state.object_sizes_scratch;
            plans[*panel] = Some((raw_visible, visible, plan));
        }
        plans
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_triple_view<'a>(
        &mut self,
        scene: &mut Scene,
        target: &'a wgpu::TextureView,
        width: u32,
        height: u32,
        camera: &'a Camera,
        lighting: &'a Lighting,
        with_overlays: bool,
        exclude_texture: Option<TextureId>,
        projection: Option<Mat4>,
        second_eye: bool,
        main_view: bool,
    ) -> passes::FrameCtx<'a> {
        // Planning needs the same computed, immutable frame settings as encoding. These
        // temporary contexts are discarded; render_inner rebuilds them in serial order so
        // the renderer's mutable per-view targets and scene preparation remain unchanged.
        let env = FrameEnv::read();
        let mut clock = StageClock::new(with_overlays);
        let args = FrameArgs {
            target,
            width,
            height,
            camera,
            lighting,
            with_overlays,
            exclude_texture,
            projection,
            second_eye,
            main_view,
        };
        self.begin_frame(scene, env, args, &mut clock)
    }
}
