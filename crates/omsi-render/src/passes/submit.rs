//! The frame's command buffers finished (side by side when there is much to finish) and
//! submitted.

use super::*;

impl Renderer {
    /// Finish the encoders and submit them: the shadow maps, the prepass, the main pass's
    /// parts, then the picture. `big`: finished on helper threads.
    pub(crate) fn finish_and_submit(
        &mut self,
        encoders: Encoders,
        main_parts: Vec<wgpu::CommandEncoder>,
        big: bool,
        with_overlays: bool,
        use_pool: bool,
        clock: &mut StageClock,
        timers: PassTimers,
    ) {
        let Encoders {
            shadow: shadow_encoder,
            prepass: prepass_encoder,
            picture: encoder,
        } = encoders;
        let profiling = self.profiling;
        let finish = |encoder: wgpu::CommandEncoder| {
            let start = profiling.then(std::time::Instant::now);
            let commands = encoder.finish();
            (
                commands,
                start.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0),
            )
        };
        let finish_opt = |encoder: Option<wgpu::CommandEncoder>| {
            encoder.map_or((None, 0.0), |e| {
                let (c, s) = finish(e);
                (Some(c), s)
            })
        };
        let (shadow_commands, prepass_commands, part_commands, commands, finish_times) =
            if let (true, Some(pool)) =
                (big, use_pool.then(|| self.encoding_pool.as_ref()).flatten())
            {
                // Every encoder is finished by whoever is free, this thread too: it no longer waits
                // for a helper the system has not run yet to finish the one it was given.
                let caller = std::thread::current().id();
                let parts = main_parts.len();
                let mut jobs: Vec<std::sync::Mutex<Option<wgpu::CommandEncoder>>> =
                    Vec::with_capacity(3 + parts);
                jobs.push(std::sync::Mutex::new(Some(encoder)));
                let shadow_idx = shadow_encoder.map(|e| {
                    let i = jobs.len();
                    jobs.push(std::sync::Mutex::new(Some(e)));
                    i
                });
                let prepass_idx = prepass_encoder.map(|e| {
                    let i = jobs.len();
                    jobs.push(std::sync::Mutex::new(Some(e)));
                    i
                });
                let parts_start = jobs.len();
                for e in main_parts {
                    jobs.push(std::sync::Mutex::new(Some(e)));
                }
                let start = profiling.then(std::time::Instant::now);
                let mut done: Vec<Option<(wgpu::CommandBuffer, f64, bool)>> =
                    run_parts(Some(pool), jobs.len(), |k| {
                        let e = jobs[k]
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .take()
                            .expect("an encoder finished twice");
                        let (c, secs) = finish(e);
                        Some((c, secs, std::thread::current().id() == caller))
                    });
                // (what this thread spent waiting: the whole less the encoders it finished itself)
                let wait = start.map_or(0.0, |start| {
                    let own: f64 = done
                        .iter()
                        .flatten()
                        .filter(|d| d.2)
                        .map(|d| d.1)
                        .sum();
                    (start.elapsed().as_secs_f64() - own).max(0.0)
                });
                let (commands, main_secs, _) = done[0].take().expect("the picture's encoder");
                let (shadow_commands, shadow_secs) = match shadow_idx {
                    Some(i) => {
                        let (c, s, _) = done[i].take().expect("the shadows' encoder");
                        (Some(c), s)
                    }
                    None => (None, 0.0),
                };
                let (prepass_commands, prepass_secs) = match prepass_idx {
                    Some(i) => {
                        let (c, s, _) = done[i].take().expect("the prepass's encoder");
                        (Some(c), s)
                    }
                    None => (None, 0.0),
                };
                let mut part_secs = 0.0;
                let part_commands: Vec<wgpu::CommandBuffer> = done[parts_start..]
                    .iter_mut()
                    .filter_map(Option::take)
                    .map(|(commands, secs, _)| {
                        part_secs += secs;
                        commands
                    })
                    .collect();
                debug_assert_eq!(part_commands.len(), parts);
                (
                    shadow_commands,
                    prepass_commands,
                    part_commands,
                    commands,
                    [shadow_secs, prepass_secs, main_secs, wait, 0.0, part_secs],
                )
            } else if big {
                std::thread::scope(|scope| {
                    let finish = &finish;
                    let shadow = shadow_encoder.map(|e| scope.spawn(move || finish(e)));
                    let prepass = prepass_encoder.map(|e| scope.spawn(move || finish(e)));
                    let parts: Vec<_> = main_parts
                        .into_iter()
                        .map(|e| scope.spawn(move || finish(e)))
                        .collect();
                    let (commands, main_secs) = finish(encoder);
                    let wait = profiling.then(std::time::Instant::now);
                    let (shadow_commands, shadow_secs) = match shadow {
                        Some(h) => {
                            let (c, s) = h.join().expect("command encoding thread");
                            (Some(c), s)
                        }
                        None => (None, 0.0),
                    };
                    let shadow_wait = wait.map_or(0.0, |t| t.elapsed().as_secs_f64());
                    let wait = profiling.then(std::time::Instant::now);
                    let (prepass_commands, prepass_secs) = match prepass {
                        Some(h) => {
                            let (c, s) = h.join().expect("command encoding thread");
                            (Some(c), s)
                        }
                        None => (None, 0.0),
                    };
                    let mut part_secs = 0.0;
                    let part_commands = parts
                        .into_iter()
                        .map(|h| {
                            let (commands, secs) = h.join().expect("command encoding thread");
                            part_secs += secs;
                            commands
                        })
                        .collect();
                    let prepass_wait = wait.map_or(0.0, |t| t.elapsed().as_secs_f64());
                    (
                        shadow_commands,
                        prepass_commands,
                        part_commands,
                        commands,
                        [
                            shadow_secs,
                            prepass_secs,
                            main_secs,
                            shadow_wait,
                            prepass_wait,
                            part_secs,
                        ],
                    )
                })
            } else {
                let (shadow, shadow_secs) = finish_opt(shadow_encoder);
                let (prepass, prepass_secs) = finish_opt(prepass_encoder);
                let mut part_secs = 0.0;
                let parts = main_parts
                    .into_iter()
                    .map(|encoder| {
                        let (commands, secs) = finish(encoder);
                        part_secs += secs;
                        commands
                    })
                    .collect();
                let (main, main_secs) = finish(encoder);
                (
                    shadow,
                    prepass,
                    parts,
                    main,
                    [shadow_secs, prepass_secs, main_secs, 0.0, 0.0, part_secs],
                )
            };
        if self.profiling {
            // These overlap across helper threads; do not add them to the stage totals.
            let keys = if with_overlays {
                [
                    "finish.shadow",
                    "finish.prepass",
                    "finish.main",
                    "finish.wait",
                    "finish.wait prepass",
                    "finish.parts",
                ]
            } else {
                [
                    "mirror.finish.shadow",
                    "mirror.finish.prepass",
                    "mirror.finish.main",
                    "mirror.finish.wait",
                    "mirror.finish.wait prepass",
                    "mirror.finish.parts",
                ]
            };
            for (key, secs) in keys.into_iter().zip(finish_times) {
                *self.stats.borrow_mut().entry(key).or_default() += secs;
            }
        }
        clock.stage(self, "finish", "mirror.finish");
        self.queue.submit(
            self.take_deferred_commands()
                .into_iter()
                .chain(shadow_commands)
                .chain(prepass_commands)
                .chain(part_commands)
                .chain([commands]),
        );
        clock.stage(self, "submit", "mirror.submit");
        let timed = timers.timed;
        if let (Some(t), false) = (self.gpu_timers[timers.view].as_mut(), timed.is_empty()) {
            t.pending = timed;
            t.unresolved = true;
        }
    }
}
