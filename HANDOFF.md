# Handoff

## Active goal • sustained performance on the physical G720

Publish a verified Android test build through the in-app updater as a GitHub
release tagged `v<versionName>` with exactly one asset named `emulator.apk`.
Keep the published tag pinned to the tested commit. Scan changes before
pushing the approved development branch. Keep local project instructions,
credentials, reports and captures out of commits.

Use only the operator-provided sandbox for private inputs, at most one run
per build. Check the local resource limits first. Keep only aggregate timing
and outcome counts. A headless run with `no-pixels` cannot establish visual
correctness, phone speed or progression through the same scene.

### Follow-up on device-vertices • first shipped in build 114

- Repeated stream-out captures check their inputs without rebuilding three maps
  on hits. `capture-lookup` measures this verification inside `capture-points`.
  All 179 GPU library tests passed locally without a device and in both
  software Vulkan modes, with no validation messages.
- The headless CLI now timestamps each resolved picture at its callback. It
  excludes startup from percentiles and includes the interval across reports.
  Eleven CLI tests passed with the measurement device enabled.
- The opt-in ARM benchmark checks a fixed 900,001-instruction loop against
  the interpreter and refuses to give a rate on any discrepancy or fallback.
  It passed on GitHub ARM in run 53163791550. This rate is specific to the loop.
- `replay-submit` adds seven canceled preparations of one qualifying submission.
  See [the renderer notes](docs/gpu-renderer.md#headless-submission-replay).
  Keep replay measurements separate from ordinary throughput comparisons.

GitHub run 53164539806 on `945fe4f` passed all five jobs, including 990
host tests with replay enabled. The replay tests exercised indexed pixels,
cancellation, ordered DMA and refusal. The private run below predates the
replay feature. Its callback percentiles use the new timing method.

| 900-second sandbox measurement | 1723e9a | 15e43f8 |
| --- | ---: | ---: |
| Submissions | 4,193 | 4,282 |
| Preparation per submission | 65.3 ms | 60.7 ms |
| Vertex capture total | 58.3 s | 38.7 s |
| Reused captures | 78,561 | 80,252 |
| Submission errors / rejections / skipped draws | 0 / 0 / 0 | 0 / 0 / 0 |

In the latter run, input verification took 11.9 s within capture. Fragment
setup took 100.8 s, including 52.7 s reading textures. The last window at
picture 4,275 averaged 183 ms per picture with median 177 ms and p95 206 ms.
This is one comparison with scripted input and no pixel execution. The
10 ms recording target remains open. The next profiling work is to measure
fragment setup with and without texture reads on repeated submissions. Check
the actual phone report for frame intervals and any interpreter fallback
before drawing conclusions about native execution or game speed.

### Android 0.28.74-dev (114) • no CPU fallback for rounding, fewer waits

- Phone evidence for 0.28.73 (report of 2027-01-02, native execution switched off, about
  13 MIPS): about 269 ms per picture in a light scene and 10.3 to 11 s in the heavy 3D scene
  with about 1,430 draws. No submission was rejected. Three programs (p1, p98, p99) failed
  their self-check, which left about 173 draws per heavy picture on the CPU. Packed results
  of p98 and p99 were 1 to 5 steps off. Clears and image copies each waited for the GPU.
- Experimental mode no longer compares device draws with the CPU renderer. Settings has
  "Check the graphics chip (slow)" to switch that on. Strict mode always checks.
- Checks of packed results accept up to 16 steps per channel.
- Textures without an image read as zeros on the device.
- Whole-image clears use the clear commands of Vulkan where the value is exactly storable.
- Images are destroyed after the last frame using them, without waiting for the device. More
  spare images are kept, and up to 64 draws are recorded per frame.
- In the heavy scene about 1,285 draws per picture still ran their vertex programs on the CPU.
  A self-check that met a draw outside the screen sent that pair of programs back to the CPU
  for good, and such pairs are common. Without the checks they stay on the device.
- About a million vertex words per heavy picture were read one at a time. Meshes whose range
  has up to 64 vertices per index now read each attribute once, and the
  device gets whole attributes instead of single words. The report lists `vertices-here-*`,
  `vertices-read-alone` and `vertices-run-here`, which say what still runs on the CPU and why.
- A refusal by the device names its source line and format in the report.
- All 991 workspace tests passed locally, and the 183 GPU tests also in both software Vulkan
  modes without validation messages. Not yet measured on the phone.
- Published from `b686736` after all five jobs of GitHub run 53199202655 passed. The release
  tag points at the tested commit. The only asset is `emulator.apk`, SHA-256
  309564562c8ab1b43b548beb33d05ab7bf3833513d404643f1474b2fffa64a53, same signing certificate.
- Two 900 s sandbox runs had no skipped or rejected draws, but show no gain: 3,794 submissions
  at 70.2 ms of preparation (`9da3eab`) and 3,502 at 74.1 ms (`b686736`), against 4,282 at
  60.7 ms before. Timers of unchanged code rose by the same 20%, which points to a slower host.
  In this light scene 767,610 vertex runs on the CPU belonged to draws of fewer than 8 triangles.

### Android 0.28.86-dev (126) • the light survey reaches the lighting passes

- Phone evidence for 0.28.85: objects are still black (seen by the tester, no log).
- The logs of 0.28.83 and 0.28.84 agree that the objects have colours and that the lighting pass over
  the picture leaves exactly zero. The comparison with the reference that should tell why never ran:
  the survey treated the pass like an object, whose part of the time was used up. Passes now have a
  budget of their own, and so do the draws for the reach of lamps.
- The survey also lists compute launches, draws that the device is not asked for, which part of a
  depth image a view reads, and light below 0.001.
- That pass reads depth and stencil of the image that also hides its pixels.
  `depths_and_stencils_are_read_in_one_draw` does the same with four depth functions, and
  `depths_are_integers_where_they_are` with one view. Both agree with the reference on software
  Vulkan, so that combination is not a general fault. A fault of the phone's driver is not excluded.
- This build is not expected to fix the black objects. It is to find the cause.
- Checks: 219 GPU tests in three modes without a validation message, 1,043 workspace tests, clippy.
  All five jobs of GitHub run 53352668524 on 41d706e. APK SHA-256
  `2b1f3777a3d59120f205b9dc875bb50267dc635b53995ebd370d0501c2076862`. Published as v0.28.86-dev.
- A 15 minute sandbox run with the interpreter had 3,830 submissions at 63.7 ms of preparation each
  (66.3 in 0.28.85). It executes no pixels and does not survey, so it only shows that nothing else broke.

### Android 0.28.85-dev (125) • draws with further vertex outputs

- Phone evidence for 0.28.84 (native execution): 2,196 pictures, median 655 ms, and about 1,900 of
  4,240 draws per picture skipped as `vertex-interface`, 588,835 skipped in all. The `ICMP` skips of
  0.28.83 are gone; the same draws then failed here. The log did not say which output was the reason.
- A vertex program may declare clip distances, leave a part of its position unwritten on some path,
  or write a layer it does not declare. Clip distances that are turned off (`0x1510`) change nothing.
  The rest is drawn in experimental mode only, with a note: `assumed-unclipped`,
  `assumed-position-default`, `assumed-layer-default`, `assumed-undeclared-dropped`. Clipping itself
  is not implemented; `clip-distances-<declared>-enabled-<on>` tells whether it is needed.
- What is still refused is named: `vertex-stage`, `vertex-position-mask`, `vertex-no-exit`.
- Compute programs sample volumes with a bias, which has no second level to choose.
- A picture whose Android surface disappears is skipped and the surface is made anew, where the whole
  session used to stop. After three such failures in a row it still stops.
- Tests: `further_vertex_outputs_do_not_refuse_a_draw`, and cases in
  `bound_vertex_programs_describe_their_inputs_and_validate`,
  `launches_sample_volumes_arrays_and_cubes` and
  `display_counts_only_successful_callbacks_including_black_pixels`. Making the surface anew is C++
  that no test runs; only the phone can show it.
- Checks: 215 GPU tests in three modes without a validation message, 1,039 workspace tests, clippy.
  All five jobs of GitHub run 53346127093 on 6101496. APK SHA-256
  `1edcc4e8bd5e152f4d3e7e956da171561fb82c2c0320190da511d34cfa944fb2`. Published as v0.28.85-dev.
- A 15 minute sandbox run with the interpreter had 3,756 submissions at 66.3 ms of preparation each
  (64.4 in 0.28.84). It stayed in the menu scenes and met none of the new notes, so it says nothing
  about the scene where only the sky shows.

### Android 0.28.84-dev (124) • a missing instruction, and a check of the lighting pass

- Phone evidence for 0.28.83 (native execution): only the sky shows in two scenes, for two reasons.
  In the last one 75,408 draws were skipped, up to about 1,500 of 4,240 per picture, because their
  program has an `ICMP`. In the earlier one almost nothing was skipped. Its light survey shows lit
  objects and a lighting pass over the whole picture that changes 0% of its target.
- `ICMP` (an integer comparison chooses between two values) is decoded, run and translated in all
  four forms, and compared with the reference on a software Vulkan device.
- Device programs now ask to keep infinities, NaN and the sign of zero where the device can
  (`VK_KHR_shader_float_controls`). Without that a compiler may assume there are none. Whether this
  is the reason for the black pass is not known.
- The [light survey](docs/gpu-renderer.md#light-survey) compares a part of the passes with the
  reference, follows black pixels back to their inputs and lists the stencil test. It starts at 300
  draws per submission instead of 1,000.
- Tests: `device_matches_executor_integer_choice`, `comparing_draws_has_no_consequences`,
  `a_comparison_only_looks_at_its_part`.
- Checks: 214 GPU tests in three modes without a validation message, 1,038 workspace tests, clippy.
  All five jobs of GitHub run 53334564979 on 03deac7. APK SHA-256
  `f4d05b83c46c7849be471fa29802499bb101cc42722ebbf3ab9e354142fab353`. Published as v0.28.84-dev.
- A 15 minute sandbox run with the interpreter had 3,867 submissions without a skipped draw, at
  64.4 ms of preparation each (63.2 in 0.28.83). It stayed in the menu scenes, so it says nothing
  about the scenes where only the sky shows.

### Android 0.28.83-dev (123) • missing blending, and textures in vertex programs

- No phone log of 122 existed when this was made. The numbers below are from the log of 121.
- Blending and clears for 12 target formats, 16-bit float and single-channel ones among them. This
  is the likely reason of 61,790 skipped draws (`blend-fmt-other`) in an earlier scene.
- Vertex programs that read textures run on the device. 484 draws per picture in the city were
  held on the CPU for that reason. Array textures in vertex programs were refused on both
  paths and now work on both.
- Draws of 2 to 7 triangles may also leave their vertices to the device, if the program loads
  nothing from global memory. A first sandbox run (441cad1) without that condition lost time in
  the menu scenes: 38 s for 323,090 address searches, against about 16 s less vertex work.
- The address search of vertex loads (115 ms per picture in the city) goes through a program once
  instead of twice: 27.5 to 8.1 us for a made-up program of 166 instructions on the test host. Results
  are also remembered, but in that run only 192 of 323,090 were known, so a program for which this
  fails stops remembering. The gain on a phone is unknown.
- Depth-only draws with constant colour rendering (2,472 skipped with `draw-f40`) pass. With
  a colour target they are still skipped, now named `constant-color-*`.
- Tests: `vertices_read_textures_on_a_device`, `several_targets_get_what_each_would_alone`,
  `searches_are_known_by_every_answer`, `bound_vertex_programs_describe_their_inputs_and_validate`.
- Checks: GPU tests in three modes without a validation message, 1,033 workspace tests, clippy. All
  five jobs of GitHub run 53326341697 on 3b0309f. APK SHA-256
  `d973e1e86670d472fa8d5319fd468d8b7264ca48da1ce4ccea00d4768201f1e6`. Published as v0.28.83-dev.
- A 15 minute sandbox run with the interpreter had 3,979 submissions without a skipped draw, at
  63.2 ms of preparation each (68.5 before the correction, 64.4 in 0.28.81). It stayed in the
  menu scenes, so it shows no gain and says nothing about the city.
- Nothing here is known to light the black city. That still needs a `LIGHT SURVEY` from the phone.

### Android 0.28.82-dev (122) • skipped programs and a light survey

- Phone evidence for 0.28.81 (native execution, pictures up to 5642): gameplay is reached. Sky,
  subtitles and menus are right, but buildings and streets are black. About 969 ms per picture in
  the city, with 6,067 draws. 1,270,524 draws were skipped because their program has an `AST`
  that was refused; 2,019 compute launches failed on a texture in one scene.
- `AST` and `ALD` with the zero register are decoded and translated. This is the likely
  cause of the skipped programs, not a proven one. Other refused transfers now name their form.
- Compute programs can sample arrays, volumes and cubes and gather, and name what a texture lacks.
- In the black city only six draws per picture were skipped: three with that program, and three
  with conservative rasterization and a corner behind the viewer, as volumes around the camera
  have. The depth planes now cut such triangles first. Whether any of these six make the world
  black is unknown. A centre beyond the viewer's plane is counted as `assumed-extrapolated-w`.
- New [light survey](docs/gpu-renderer.md#light-survey) in the shared log, to find the pass whose
  inputs are lit and whose output is black.
- Tests: `direct_vertex_transfers…`, `bound_vertex_programs…`,
  `launches_sample_volumes_arrays_and_cubes`,
  `conservative_triangles_behind_the_viewer_are_cut_first`,
  `a_survey_changes_nothing_and_tells_what_draws_leave`.
- Checks: GPU tests in three modes without a validation message, 1,029 workspace tests, clippy. All
  five jobs of GitHub run 53313284729 on 70f1046. APK SHA-256
  `89ce0b9d9f01dfda1f7387464b578000c9a3baf935d2938edf7edae0a4b99cd6`. Published as v0.28.82-dev.
- A 15 minute sandbox run with the interpreter had 2,557 pictures without a refused or skipped
  draw. It pressed buttons and touched the screen, but stayed in the menu scenes (about 3,900
  draws) and did not reach the city. It has no pixels, so it says nothing about the black world.
- Blending on 16-bit float and single-channel targets was missing (see 123). It is the likely
  reason of the 61,790 skipped draws with `blend-fmt-other` in an earlier scene.

### Android 0.28.81-dev (121) • draws that were lost, and streams per instance

- Phone evidence for 0.28.80 (native execution, pictures 2194 to 3577): no stop and no rejected
  submission. About 245 ms per picture up to 2340, about 157 ms from 2440 to 3330 and 31 to 60 ms
  from 3397. From about 2344 draws were counted but hardly any reached the raster, so the later
  times are not progress. The main suspect is the rule of 0.28.80 that a viewport swizzle of zero
  draws nothing, together with a zero that came from a missing reset value. Not proven: the
  new counts `swizzle-zero-replayed` and `swizzle-zero-sent` will show where it came from.
- Registers that macros read or replay without anybody having written them have reset values. A
  swizzle of zero counts as never set in experimental mode. The rule of 0.28.80 is gone.
- Streams that advance with the instances are read, with divisor and first instance. They were
  nearly all of the 2.27 million skipped draws (`refused-blocks-draw-1880`). These draws now cost
  time: every instance has its own vertex table.
- The log tells anonymous, file and shared memory apart (3.4 to 4.9 GB in the last report).
- Tests: `replay_sends_reset_values_for_what_was_never_written`,
  `a_viewport_swizzle_of_zero_is_like_none`, `a_stream_can_advance_with_the_instances`,
  `instances_read_their_own_elements`.
- A stream-out capture that has to run again shares its vertices between threads
  (`share_vertices`). They work with a copy of the constants; the calling thread then reads every
  used word itself and compares. See [the renderer notes](docs/gpu-renderer.md#repeated-stream-out-captures).
- Test: `skinned_vertices_run_together_as_they_do_alone` with 2, 3 and 7 threads, a wrong copy,
  and missing inputs.
- Checks: 205 GPU tests in three modes without a validation message, 1,024 workspace tests, clippy.
  All five jobs of GitHub run 53290646775 on 0892e2b. APK SHA-256
  `f3443930973fe176dc7dab2c24cfee8fa7c2a112be45d1d76e1d27d7db9e0325`. Published as v0.28.81-dev.
- A 15 minute sandbox run with the interpreter had 3,761 pictures (3,636 before) and 64.4 ms of
  preparation per submission (68.1 before), without a rejection. It never showed a swizzle of zero
  or a stream per instance, so the two corrections for the phone are only covered by tests.

### Android 0.28.80-dev (120) • a picture with many writes, and draws that were left out

- A submission may write 262,144 separate ranges (4,096 before), and a finished submission that
  cannot be published is named in the log. Build 119 stopped at picture 1796 with a submission that
  was prepared and then refused without a name. The old limit is the likeliest cause, not proven.
- Strips are drawn with and without indices, and so are longer lists without indices.
- `IADD3` takes halves and shifts. Flags and carries are still refused, now by name.
- A viewport that makes every component X draws nothing instead of being refused.
- A bank bound with more bytes than are mapped goes to the device up to the first gap
  (44,325 refusals in the phone report of 119).
- Checks whether the texels of a texture are unchanged look at names by place and skip the walk
  over later writes if none is near. `fragment-setup` is timed in parts.
- Tests: `arrays_draw_like_index_lists`, `strips_draw_like_lists`,
  `a_flattening_viewport_draws_nothing`, `banks_may_end_before_their_bound_size`,
  `readable_bytes_end_at_the_first_gap`, `effects_may_write_many_places_up_to_a_limit`, and
  `IADD3` against the interpreter.
- Checks: 202 GPU tests in three modes without a validation message, 1,021 workspace tests, clippy.
  All five jobs of GitHub run 53277255631 on ecd6dc6. APK SHA-256
  `4a50582f32e41378166ce12e068e15b75db79a1e8df511ceb8455c755d459527`. Published as v0.28.80-dev.
- A 15 minute sandbox run with the interpreter had 3,636 pictures (3,944 before) and 68.1 ms of
  preparation per submission (65.3 before), no error and no rejection. The start, which draws
  nothing, also took 11 % longer, so this is likely the server. Of `fragment-setup` (103 s),
  `setup-textures` took 94 s, 60 s of them in `read-texels`.

### Android 0.28.79-dev (119) • unknown render settings, memory that vertices load from

- The override of the render condition (`0x1944`) is carried out and the switches for geometry
  counters (`0xd68`) are accepted. A skipped draw no longer runs the census.
- Vertex programs on the device can load from addresses that differ between vertices if
  `ranges.rs` finds limits for them. See [the renderer notes](docs/gpu-renderer.md#memory-that-vertices-load-from).
- Tests: `render_predicates_observe_pending_reports_and_preserve_rollback` (all modes, unknown
  values, persistence), `vertices_load_from_addresses_of_their_own` (two kinds of address on
  the device, a third stays on the CPU), translator and range tests.
- Checks: 197 GPU tests in three modes without a validation message, 1,013 workspace tests, clippy.
  All five jobs of GitHub run 53270218051 on 69be320. APK SHA-256
  `c20ff424b51a1d91aaf5fc23836c895d522520faecaafcba64a046b394770304`.
- A 15 minute sandbox run with the interpreter had 3,944 pictures (3,879 before), 65.3 ms of
  preparation per submission (66.0 before), no error and no rejection. It has no device for
  vertices and does not reach the scenes in question.
- Phone report (2027-01-02, direct execution on): about 1,172 ms per picture in the heavy scene
  (pictures 1500 to 1598) and 476 ms in a later one (1690 to 1794), no gain against 118. Of the
  476 ms, `draw` took 233, `capture-points` 98, `commit-submit` 41, `compute` 32, and waiting for
  sample counts 30. About 421 draws per picture had their vertices on the device.
- It stopped at picture 1796. 2,178 draws had been skipped: `IADD3` 1,260, strips 267, a viewport
  swizzle of zero 117.

### Android 0.28.78-dev (118) • vertex programs on the CPU run in groups

- Groups of 16 vertices now handle constants at offsets that differ between vertices (bone
  matrices) and attributes at once, where each vertex took its own way before.
- Constants a launch has read are in flat pages (`words.rs`), not a hash map. Exports leave a
  group sorted, finished vertices are found by number, and incomplete groups run together.
- Tests: random programs with such loads, attributes and exports agree with the
  one-at-a-time interpreter; `skinned_vertices_run_together_as_they_do_alone`,
  `vertices_that_ran_are_found_by_number`. A synthetic skinned vertex takes 0.8 to 0.9 us on
  one server core.
- Checks: 196 GPU tests in three modes without a validation message, 1,008 workspace tests, clippy.
  All five jobs of GitHub run 53264142927 on d61231b. APK SHA-256
  `c76da0d6669433b716d72b5f6fade20776e3d31b6d81302c53a617f0d42c82cc`.
- A 15 minute sandbox run against build 117: `capture-vertices` 0.79 ms per run (1.56 before),
  `vertices-together` 14.4 us per draw (14.0 before, so no gain for small draws). No skipped draw.
  Preparation took 66.0 ms per submission (61.8 before) and 3,879 pictures were reached (4,165
  before): `read-texels`, `commit-submit` and `device-fetch` rose by 11 to 26% per call in code that
  did not change. A slower host is likely but not proven.
- Phone report (2027-01-02, direct execution on): passed picture 1229, where 117 was meant to
  fix the endless wait, and rejected no submission. The heavy scene took about 1.0 s per
  picture (4.6 s in build 116), a later one about 0.5 s. From picture 1278 on it took 12.5 s:
  about 4,370 draws per picture were skipped because of `0x1944` and `0xd68`, at 2.9 ms each.
- Of the 947 ms of preparation in the heavy scene, vertices on the CPU took 338. 537 draws per
  picture stayed there because of six pairs of programs, five of them for `load-address`.

### Android 0.28.77-dev (117) • a picture is prepared once and its meshes are kept

- Phone report of build 116 with direct execution on: no crash, game code about 10 ms per picture.
  The heavy scene took about 4.6 s per picture, because draws inside a refused BEGIN still
  started the preparation again: four times at about 1.1 s. Pictures prepared once took about
  1.05 s. Picture 1229 never ended: two submissions were refused as a whole and nothing
  signalled their syncpoints.
- A refused BEGIN now takes its draws with it in place. A submission refused as a whole still
  carries out its host methods (experimental mode only, counted and named).
- `meshes.rs` keeps index lists and vertex tables while the memory behind them is unchanged, by
  the stamps of `Watch`. The walk that finds which constants a program reads for levels and
  addresses is done once per program (321 to 117 us in a host benchmark).
- The names of all methods of a submission are collected only after a failure.
- New timers: `read-methods`, `reach-levels`, `reach-loads`; new counts: `methods`, `mesh-kept`,
  `vertices-kept`, and `transform-...` for the refused transforms.
- Tests: `draws_of_an_unknown_topology_do_not_start_again`, `kept_vertices_follow_their_memory`,
  `the_signals_of_a_submission_come_without_the_rest`, `a_mesh_is_kept_until_its_memory_changes`,
  `what_is_not_used_goes_first`.
- Checks: 193 GPU tests in three modes without a validation message, 1,005 workspace tests, clippy.
  A 15 minute sandbox run with the interpreter had 4,165 pictures (4,012 before), 832,130
  device draws and no rejected submission. It does not reach the heavy scene of the phone.
- The first GitHub run failed: the scene of a test needs 1.45 MB of stack unoptimized, out of
  2 MB for a test. Those tests now have 4 MB unoptimized. Optimized, the depth clear scenes fit in
  512 KB, and the game has a 16 MB stack in the app.
- All five jobs of GitHub run 53260635520 on c4c0dd9. APK SHA-256
  `50d003111ed07d886072da1311519e2a4461275c16382e46f99fbe280683df5e`.
- Speed on the phone is not measured yet. About 1 s per picture is expected in the heavy scene,
  which is still far from 40 fps. Stream-out captures on the CPU (about 137 ms) are next.

### Android 0.28.76-dev (116) • one refused command no longer repeats the whole picture

- Phone report of build 115 with direct execution on: it works. The game ran to picture 1003
  without a crash or a rejected submission, and its code took about 9 to 10 ms per picture.
  Pictures took 1.9 to 3.1 s in the light 3D scene and 26.5 s in the heavy one.
- The heavy picture was prepared ten times at about 2.6 s each: nine commands per picture were
  refused, and each refusal started again from the first draw. Such a command is now skipped
  in place, as it has changed nothing by then. Compute report semaphores are implemented.
- Of 622 draws in one heavy attempt, 218 ran their vertices on the CPU because of clamped depths,
  and 59 were drawn on the CPU because of a target format. The device now clamps the range zero
  to one with open planes. `R8_UINT` targets and textures are on the device too. That the phone
  has exactly these two cases is an inference; the report now names the range and the format.
- Textures of whole numbers and array samples of a single layer no longer refuse a draw.
- New tests: `refused_methods_are_left_out_without_starting_again`,
  `compute_reports_release_in_order_and_refuse_what_is_not_modelled`,
  `clamped_vertices_on_a_device_agree`, `whole_bytes_agree_with_a_device`,
  `whole_numbers_keep_their_bits_and_take_no_filter`. The scenes with an `R8_UINT` target now
  have to run on the device.
- Checks: 188 GPU tests in three modes without a validation message, 1,000 workspace tests, clippy,
  and all five jobs of GitHub run 53215413816 on f34f1e1. A 15 minute sandbox run with the
  interpreter had 4,011 pictures, 801,285 device draws and no skipped draw. It did not meet
  the refused commands, clamped depths or `R8_UINT` targets, so only tests cover those.
- APK SHA-256 `a365c255c1be9cfbfb146b42f7964a037c25b6f6e93f1860c74c5ade9c2a3e65`.
- Speed on the phone is not measured yet.

### Android 0.28.75-dev (115) • direct execution could not be interrupted

- Phone report of build 114 with "Run game code directly" on: no picture. The
  last status came 3 s after the start (452 native turns, 169 ms guest time, 149
  supervisor calls, no GPU work). One engine call then never returned.
- Cause found in the code and reproduced on GitHub's ARM machine (run
  53206810525, commit 8768016): a turn whose timer fires before guest code is
  entered loses the signal. The timer was one-shot, so a guest loop ran for ever.
  The phone log cannot prove that this was the only cause.
- The timer repeats now and a turn lasts at least 10 µs. Tests:
  `a_turn_ends_even_if_its_time_is_over_before_it_starts` and the short turns in
  `tests/guest.rs`.
- The app logs what an engine call is doing when it takes 5, 10, 20, 40 s. If a
  directly run game shows no picture for a minute, the next start of the same
  version uses the interpreter and says so. Switching the setting clears that.
- Includes the shared pins described below.
- Checks: 184 GPU tests in three modes without a validation message, 995 workspace tests, clippy,
  and all five jobs of GitHub run 53207196009 on 964ef93. A 15 minute sandbox run of the game with
  the interpreter had no skipped draw (684,328 device draws). Direct execution of the game itself
  can only be tested on the phone. APK SHA-256
  `706f4e1816115ab093466e484eed3f3b7240ceb326452a831dedb23255f22d53`.

### Shared pins, released in 115

- Draws of a submission share the pinned memory of images and descriptors instead of pinning it
  for every read, and a submission holds each of them once. In the sandbox runs about three of
  four image reads repeated an earlier one of the same submission.
- A view joins neighbouring regions of the same memory into one range.
- `input-pieces` counts the ranges of newly pinned inputs.
- All 993 workspace tests passed locally, and the 184 GPU tests also in both software Vulkan
  modes without validation messages. Its effect on speed is not measured yet.

### Android 0.28.73-dev (113) • images stay on the GPU between submissions

- Published from `e0325fa` after all five jobs of GitHub run 53161980391 passed.
  The release tag points at the tested commit. The only asset is `emulator.apk`.
  The signer, launcher, version, native libraries and GitHub digest were verified.
  SHA-256 `05d3cb748e0a09e04b2edd6032f72d296f610bef9855cf1e1004e7697c244018`.

- Results of device draws stay on the device across submissions and are only fetched when the
  game, a CPU draw or the screen needs them (docs/gpu-renderer.md). Up to 256 images or 768 MiB
  are kept, and up to 1,024 results or 768 MiB can be owed to memory.
- Vertex programs whose inputs did not change are not run again for empty instances.
- A chain of texture levels, each made from the one before, is drawn on the device. It was 10
  draws of every picture on the CPU, and the fetches and uploads around them.
- A draw of a single pixel may read its own target, depth images are sampled where they are,
  and clears of only depth or only stencil stay on the device.
- Textures with several levels, depth read as packed integers, and volumes drawn slice by
  slice are sampled from the images on the device. Before, each was fetched and uploaded again.
- If only some layers or levels were drawn, the others are loaded beside them. Draws that read
  only the stencil of a packed depth image get it from the device too.
- The interpreter refused too little: some words that ARM leaves undefined ran as their
  neighbours. Of 12 million random words, 1,438,448 are now accepted and LLVM knows them all.
- Captured vertices (stream-out) are kept while their inputs do not change.
- Shader constants are read 64 bytes at a time. Only the words that were asked for count as
  read, so later writes next to them are still no conflict.
- Guest code can run directly on arm64 (`emulator-host-memory`, `emulator-native`,
  docs/native-execution.md): a setting of the app, off by default, for packaged games only and
  only for games you trust. Where it cannot start the interpreter runs and the report says why.
  For it, the kernel takes the guest's memory layout as a value instead of fixed addresses.
- The first build that kept images gave no gain: a picture uses more than the 32 images that
  were kept then, so each was dropped before its next use.
- In the 900 s sandbox runs with scripted input and the no-pixels device, submissions rose
  from 2,006 on 0.28.72 to 4,193 on 1723e9a. The last run had zero submission errors,
  rejections or skipped draws. It stayed in the light scene. The last 25 pictures averaged
  190 ms each, including 65 ms in preparation, with median 188 ms and p95 203 ms.
  The guest requested interval 2 at 60 Hz. No change to game speed or display timing.
- The stencil change reduced device fetches from 8,766 to 4,514. The previous run had
  4,226 submissions, so total throughput did not improve in that comparison. Presenting
  still fetches the picture. Direct presentation and the render thread remain open.
- Android reports native time separately from interpreter instructions. FPS uses pictures
  presented. The log records median and p95 of up to 120 consecutive presentation intervals
  measured by the worker, excluding pauses and gaps where several frames arrived together.
- Local checks on 1723e9a passed 984 workspace tests, including 178 GPU tests repeated in
  both software Vulkan modes without validation messages. Clippy passed. The later native
  timing and layout changes passed the relevant host tests and Android ARM type check.
  The ARM job on GitHub ran all 12 homebrew comparisons on e0325fa. Static programs with
  low-only descriptors or fixed addresses use their linked image base.
- Phone speed, the heavy scene and native execution on Android remain unverified.

### Android 0.28.72-dev (112) • a picture that does not fit no longer stops the game

- Phone run of 0.28.71: stopped at picture 716. Two submissions were refused by the emulator's
  own memory limit and never signalled, so the game waited for ever. The limit counted every
  device draw's whole target again; it now counts each live image once.
- What still does not fit is left out and named, and the submission signals its end
  (docs/gpu-renderer.md, "Draws left out"). Strict mode is unchanged.
- App: speed, picture and state are in a strip below the game picture, not on top of it. The
  log has the swap interval and guest time of each picture and a probe of what the phone
  allows for running guest code directly.
- Compiled pipelines are kept between runs; native code is optimised in the debug APK; arm64
  builds use LSE, RDM and CRC; the emulator thread has display priority and a speed hint.
- CLI build feature `no-pixels`: draws go to a device that does nothing and A is pressed now
  and then. For time around the pixels only; its pictures are blank.
- Not done from this step of the plan: translated programs are not kept on disk. Translation
  is not among the measured hot spots.
- VPS run of the real game with `no-pixels` (one core, 900 s, a light scene): no refused
  submission; 360 ms a picture, 233 of them preparation, 3.5 M guest instructions and 3,838
  draws, most of them empty instances. The game asks for swap interval 2 (30 fps at 60 Hz).
  The heavy scene of picture 716 was not reached there, so only tests cover that fix so far.
- APK SHA-256 `5c5974e33021c7179aefa66ce9b7cf8df7fcca1026e6ecd76daad00b0053b420`, built on
  GitHub from `af93333` with the same signing key. Published as `v0.28.72-dev`. No phone run
  yet.

### Android 0.28.71-dev (111) • packed depth pairs pass the device check (2027-01-01)

- Phone run of 0.28.70 (RMX5061, Immortalis-G720): no crash and no refused submission, 1,367
  frames in 1,835 s, with a 3D picture at the end. Frames 679-1324 averaged 440 ms; the
  heavy 3D frames took 17-22 s, of which draws were 14-17 s and the device itself ~0.06 s.
- Four of the five programs that failed the device check there store one 24-bit value as two
  12-bit halves. In the reported pixels the device was at most one step away, but a carry
  between the halves made both look wrong. The check now compares such a pair as the one
  number it is (`-packed-N` counts them). The fifth program's pixel was not in the log.
- Expected, not measured: those programs stay on the device, so the CPU depth reads, pixel
  shading and fetches they caused (~9-10 s of a heavy frame) should mostly go.
- Vertex programs of indexed draws can run on the device (docs/gpu-renderer.md).
- Size queries (TXQ) of array textures are answered. They probably refused one or both of the
  two draws that every heavy frame skipped. `tic-view-*` names the kind of view if not.
- Checks on GitHub: 941 workspace tests, and 160 GPU tests per mode against a software Vulkan
  device, translated programs validated by spirv-val. No phone run yet.
- APK SHA-256 `242c97dc838039c5130115ce5586afa152024f737ddba818624256f19e021174`, built on
  GitHub from `9dcaa42` with the same signing key. Published as `v0.28.71-dev`.
  Physical-device evidence: none yet. Not run on the AVD.

### Android 0.28.70-dev (110) • detailed 3D scenes take a fraction of the time (2026-12-31)

- Phone run of 0.28.69 (RMX5061, Immortalis-G720): no crash and no refused submission, 678
  frames in 767 s, past the stop at frame 666. From about frame 671 a frame took ~46 s
  (~29 s of it vertices), which looked like a black screen that had stopped.
- Cause: a vertex program with an indirect jump table ran one vertex at a time and built its
  control flow again for each. Its tables are now resolved first, as for fragment programs,
  and its vertices run in batches.
- A triangle that is turned away, off the screen, beyond the depth range or between pixel
  centers is dropped once per draw, before any other work (`between-pixels`, `off-screen`).
- Once a draw's first triangle is left to the device, others that differ only in their
  corners follow without the checks (`alike-triangle`).
- A depth bias of zero is no bias. It kept nearly every draw off that short way.
- Decoded textures may take 1 GiB instead of 384 MiB, and those on the device 768 MiB. A
  frame of the scene did not fit and was decoded again each time. Whether a texture was
  written since its last use is found through the index of writes.
- A draw of more than 4,096 triangles never went to the device, however few were visible.
  All sizes do now, with 64 MiB of corners as the limit (`vertices`).
- The stand-in for a cube texture that nothing reads had six pieces, where a cube has one.
  Every device refused it: `device-limit-L969`, ~19 draws a frame on the phone.
- Host, a heavy frame (~775,000 triangles) took ~2.7 s instead of
  ~21 s. The private diagnostic has no device, so this has no device time in it.
- The app shows "Working on picture N • S s" when a picture takes over three seconds.
- A device check that fails now reports the program's operations, inputs and one wrong
  pixel, to explain the five programs that fail it on the phone (~337 draws per frame).
  The report grew from 8192 to 16384 bytes for that.
- Checks: 933 workspace tests, 154 GPU tests in each of three device modes without
  validation messages, Clippy and format.
- Unmodified CLI SHA-256 `92901895ef9806c10fa3f989a09a3ee221ba0e17aea220eccc407e9d3020374f`:
  exit 0, 623 frames in 900 s, 2,326,732 draws, no refusals. Builds and tests ran beside it;
  earlier runs had 641 to 678 frames.
- APK SHA-256 `ced0c5537270c3b957058f2a241b76f31b6df0e068abbbf20da0e12d86999e53`, same signing key.
  Installed on the shared AVD, the installed file has the same hash and the scan-out check passed. Published as `v0.28.70-dev`.
  Phone run: see 0.28.71.

### Android 0.28.69-dev (109) • refused draws are left out in experimental mode (2026-12-31)

- By decision of the user, a draw or clear that is refused no longer stops the picture in the
  experimental mode. It is left out, counted (`skipped-draw`) and named in the status line
  (`skipped draws xN`, `draw [names] xN`). Without that mode, and in the CLI, it still
  refuses its whole submission.
- `MethodState::prepare` stays all-or-nothing. A draw refused before it had any effect is
  passed over at once. If it is refused later, everything is prepared again without it, at
  most 32 times per submission (`prepared-without-draw`). State and constants sent before a
  draw that is left out are kept.
- Not left out: capacity limits, memory errors, and conflicts only found once the whole
  submission is prepared. These still refuse it.
- Unknown 3D state that draws with colour went past silently is now listed as
  `assumed-state-<offset>` in the experimental mode.
- Tests: a frame with a refused draw, two of them, or a refused clear has the same bytes as
  one without them, with and without a device. Feedback found after drawing takes the
  second path. The setting of the app switches it on, and nothing else does.
- Checks: 928 workspace tests, 149 GPU tests in each of three device modes
  without validation messages, Clippy and format.
- Unmodified CLI SHA-256 `75693425c58e15ed8a5e81c2628aba277e4eb9d8d223726831368db0a583ca6d`:
  678 frames, 2,534,852 draws, no refusals, so the replay does not exercise skipping.
- APK SHA-256 `85f8686094c4cb8adcd42abc6fc23719c16e4f9fc84a40f064ca9b2283d7da7f`, same signing key.
  Installed on the shared AVD, the installed file has the same hash and the scan-out check passed. Published as `v0.28.69-dev`.
  Phone run: see 0.28.70.

### Android 0.28.68-dev (108) • varyings that a vertex leaves unwritten (2026-12-31)

- Phone evidence for 0.28.67-dev (RMX5061): no crash, past the text screen of the
  earlier runs, 666 frames and 1,687,978 draws. Then 2 submissions were refused
  (`UnsupportedDrawState`), which stops the GPU channel: the picture froze while the
  program and its sound went on. The log did not say which draw it was.
- A host diagnostic that skips refused draws had exactly two in the same part of the
  run. A pixel program reads a varying that no vertex exports. That this is
  also the phone's refusal is likely, not proven.
- In the experimental mode such components now get the default (0, 0, 0, 1), counted as
  `assumed-varying-default`. Both the reference path and the device use it. Without
  that mode the draw is still refused.
- The status line of the app now names refused draws, for example
  `draw [shade-attribute refused-input-b0-smooth-absent] x1`. Fixed names only.
- Still open: 3D scenes are far from full speed; vertex programs and part of the
  pixel work run on the CPU. Self-checks on the phone fail for five programs, which then
  stay on the CPU.
- Checks: 927 workspace tests, 148 GPU tests in each of three device modes
  without validation messages, Clippy and format.
- Unmodified CLI SHA-256 `2d0ca2ab90005101e096c9629ed05ea258e74f193db3b193cbb23f64325f40c0`: the
  sandboxed run ended at its 900 s limit with 654 frames, 2,444,036 draws and no
  refused submission. The diagnostic build reached 778 frames without a skipped draw;
  its earlier run had skipped two.
- APK SHA-256 `b6c5696d1ef0b95684663c40c7c8286da072d51806c558f5e0a06f4d9d07091b`, version
  code 108, same signing certificate; the installed copy on the shared AVD had the
  same hash and the scan-out test passed. Published as release `v0.28.68-dev`.
  Physical-device evidence: none yet.

### Android 0.28.67-dev (107) • crash of checked draws (2026-12-31)

- Phone evidence for 0.28.66-dev (RMX5061): 51 frames, 169,983 draws, 0
  rejections, then the app itself panicked after 122 s.
- Cause: draws 0, 4, 40 and 400 of each program run on the device and on the
  reference path. The list of vertex and global reads was still borrowed while
  the reference path added to it. New in 0.28.66, and only reached with a device,
  so the CLI runs could not show it. The list is now borrowed for the overlap
  test only.
- A device test reads global memory in a draw that is checked. It fails with the
  same panic on the old code.
- A panic in the app is now reported with its file, line and message.
- Instances that cover nothing are looked for ahead and skipped (host: 2.26 M
  prepared draws became 140,020), and vertex results are shared without copies.
- Still open: 3D scenes are far from full speed, most of their draws run on the
  CPU, and vertex programs are the largest cost.
- Checks: 924 workspace tests, 145 GPU tests in each of three device modes
  without validation messages, Clippy and format.
- Unmodified CLI (SHA-256 `405838a90dd051583e39c826d56085b4aae37d613eb71dfe4ac1f6ce06e1d63f`):
  sandboxed run ended at its 901 s limit with 641 frames, 2,394,844 draws and no
  refused submission. A diagnostic build with checks on and a device that answers
  with nothing finished 772 frames, 108,939 device draws and 401 checks without a
  panic. Its results were not judged.
- APK SHA-256 `50a289c96529193b25247cdac8abf0322bfb874b4bc7a5f78045bfcc3585cbfb`, version
  code 107, same signing certificate; the installed copy on the shared AVD had the
  same hash and the scan-out test passed. Published as release `v0.28.67-dev`. Phone run: see 0.28.68.

### Android 0.28.66-dev (106) • clock, thread and instruction fixes (2026-12-31)

- Phone evidence for 0.28.65-dev (RMX5061): 0 rejections, about 432 ms per frame
  (about 1.3 s in 0.28.64) at 3,829 draws. The game stayed at a message at the end
  of the setup screens.
- Cause of that: the system counter register always read 0, so everything the
  game timed with it stood still. It now follows guest time at 19.2 MHz, and
  GetSystemTick gives the same value.
- Frames are shown on a 60 Hz grid in guest time with the swap interval the game
  asks for, and the buffer event is signalled when a buffer becomes free. This
  alone did not cure the message.
- Four CPU instructions were wrong: AND/ORR/EOR with an immediate could not write
  SP, SBFIZ extended from the wrong bit, BLR X30 read its target after writing it,
  and vector FRINTI did not decode. All of the interpreter was reviewed again.
- Threads: mutexes, condition variables and address waits wake by priority;
  a mutex holder inherits the priority of its waiters; a thread in a critical
  section it announced is left on its core (SynchronizePreemptionState). Without
  the last one three threads could spin for ever on a lock whose holder never ran.
- Clearing a handle named "current thread" no longer closes the main thread, and
  the limits for mappings and kernel objects match what a large game needs.
- Commands continue across the segments of a submission, also inside a
  subroutine, segments may be larger, and a refused shader names its cause.
- Compute launches run, see `docs/compute.md`. The report trigger of that class
  is still refused.
- New for 3D scenes: R8_UINT targets, several targets in one draw with overdraw,
  depth-only draws that discard, 128-bit global loads, 3D TEXS forms, lookups into
  3D, array and cube images and into images with several levels from vertex
  programs, signed and unsigned normalized 16-bit and signed 8-bit textures, the
  legacy clamp of samplers, write masks for single channels, all ten colour and
  alpha blend factors, and ISCADD with condition codes.
- Fixed: the two array lookups had their level choice swapped on the device, a
  finite colour too large for a packed float became infinite, and huge or
  non-finite texture coordinates stopped a draw.
- A large scene is prepared faster: pixel writes of a draw are one grouped copy,
  overlap checks use block summaries, vertex reads are merged. On the host the
  first submission of the 3D scene went from 357 s to about 7 s (measured with a
  device that answers with nothing, and with draws skipped that were not yet
  supported then). That run now has 772 frames, 2,257,269 draws, no skipped draw
  and no refused submission.
- Limits of one submission: 64 GiB of repeated reads (time, not memory).
- Still open: draws of the 3D scene mostly run on the CPU, vertex programs are the
  largest cost, and the result on the phone is not known.
- Checks: 922 workspace tests, 144 GPU tests in each of three device modes
  without validation messages, 143 shader tests with a device, Clippy and format.
- Unmodified CLI (SHA-256 `6df3b0fabe3ce237c40dcf7713276702547744ae5a47910a73f447a5a15dfa7b`):
  sandboxed run ended at its 901 s limit with 660 frames, 2,466,740 draws, no refused
  submission and no recorded rejection. 2,350,837 of those draws cover no pixel.
- APK SHA-256 `c219c56d00cb889a5078cfa4b1089407c22dd00c3cc2ca61b162e68a01b29c82`, version
  code 106, same signing certificate as before; the installed copy on the shared AVD
  had the same hash and the scan-out test passed. Published as release
  `v0.28.66-dev`. Phone run: see 0.28.67.

### Android 0.28.65-dev (105) • faster frame preparation (2026-12-30)

- Phone evidence for 0.28.64-dev (RMX5061): 988 frames, 0 rejections, about 1.3 s
  per frame at the end. Every device draw was submitted and waited for, because
  its sample count was read at once. An earlier note that this was not a
  per-draw wait was wrong.
- Sample counts stay on the device until a report needs them.
- Decoded textures and their uploads are kept until their memory changes.
- Clears between draws keep their order when the device fills the image.
- Less bookkeeping: layout of whole tiles in one step, long writes listed in
  64 KiB blocks, clears filled by pattern, notes undone instead of copied.
- Host profile of the 3D scene with a device that does nothing, 3,695 draws per
  frame: `prepare-submit` 257.9 ms before the last three changes, 175.9 ms after.
  This is a computer, not the phone, and leaves out the device's own time.
- 95% of the scene's draws are triangles without area. Whether the game means
  that or an input is wrong is not known.
- Still open: program `p1` fails its self-check; 363 draws were refused for a
  texture whose length did not match (the 17-texture guess below was wrong).
- Checks: 632 workspace tests outside the GPU crate and 136 GPU tests, the latter
  also on llvmpipe (checked, lazy, and without D24) with silent validation;
  Kotlin unit tests; Clippy exit 0; credential scan. Unmodified CLI
  `fb0bca59...` without input, full sandbox run: 675 submissions, 0 rejections,
  ended by the time limit (no Vulkan device there). AVD install and `vi-scanout`.
- APK SHA-256
  1f79828d745f694ecc68d557382ecb10dfb28ca82e84571326b5051963f8ab0a, same signing
  certificate. Published as GitHub release `v0.28.65-dev`. Phone run: see 0.28.66.

### Android 0.28.64-dev (104) • fixes from the first phone run of the 3D scene (2026-12-30)

- Phone evidence for 0.28.63-dev (RMX5061): 24,743 draws done by the graphics
  chip. The 3D scene ran at about 1.2 frames per second, its last part at one frame
  in 5.2 s, of which about 2.3 s was shading on the CPU. It stopped after 402
  frames at a missing service, `prepo:u`.
- `prepo:u` (play reports) accepts well-formed reports and drops them. Nothing is
  stored, logged or sent. Unknown commands still fail.
- One program was rejected there by the self-check (3,384 of 4,096 pixels wrong).
  It has four sines and no texture, the form of noise from last digits. Sines are
  now computed exactly enough, and products and sums are never fused by the host.
  That this was the cause is likely, not shown: it needs a phone run.
- 12 draws per frame were refused as `device-limit`. Candidates, all handled now:
  a program with 17 textures (seen in the replay; Vulkan promises only 16, more
  now go through descriptor indexing) and quad operations (now derivatives, where
  only differences are taken). If it is something else, the reason names the line.
- Draws from 64 pixels up go to the device; it was 1,024.
- Private scripted replay (no Vulkan device): 454 submissions, 0 rejections. By
  eligibility alone 99.89% could go to the device.
- Still on the CPU: all vertex work, triangle setup, copies and presentation. So
  this version is not expected to reach 60 fps.
- Unmodified CLI `fdeed2ea...` without input, full sandbox run: 542 submissions,
  0 rejections, ended by the time limit. It has no Vulkan device, so it checks the
  reference path only.
- Checks: 632 workspace tests outside the GPU crate and 133 GPU tests, the
  latter also on llvmpipe (checked, lazy, and without D24 with descriptor
  indexing forced) with silent validation; Kotlin unit tests; Clippy exit 0;
  credential scan; AVD install and `vi-scanout`.
- APK SHA-256
  1c4c7b864bc4d35e34fe7aa29776e0ae1c3603e98134f2d969b3720597ba73fa, same signing
  certificate. Published as GitHub release `v0.28.64-dev`. Not run on a phone yet.

### Android 0.28.63-dev (103) • 99.7% of scene drawing can go to the graphics chip (2026-12-30)

- Clears of a target that is on the device are done there (`device-cleared`), so
  the next draw no longer loads the image again.
- A varying that the vertices lack is marked in a program variant. Only a visible
  pixel that reads it is refused, as on the reference path (`varying-marked`).
- Global loads whose address follows from the constants of a draw are resolved
  before it (`global-constants`), and sums with a carry are translated. Tests
  cover this, but the only program of the game that needs it is still refused, at
  a conversion of a 64-bit integer to a double.
- Private scripted replay (reaches the 3D scene, no Vulkan device): 462
  submissions in 902 s, 0 rejections, 1.50 million draws. By eligibility alone,
  99.75% of 4,486 Mpx could go to the device; it was 98.13%. Remaining: small
  draws 0.14% (an overcount), that conversion 0.09%, one draw without a texture
  0.02%, one masked draw.
- Still on the CPU: all vertex work, triangle setup, copies and presentation. So
  this version is not expected to reach 60 fps.
- Next: vertex programs and triangle setup on the device, images that outlive a
  submission, presentation without a copy.
- Unmodified CLI `7d391dd6...` without input, full sandbox run: 575 submissions,
  0 rejections, ended by the time limit. It has no Vulkan device, so it checks
  the reference path only.
- Checks: 627 workspace tests outside the GPU crate and 133 GPU tests, the
  latter also on llvmpipe (checked, lazy, without D24) with silent validation;
  Kotlin unit tests; Clippy exit 0; credential scan; AVD install and
  `vi-scanout`.
- APK SHA-256
  e9348a985de7cd93a173bcdaae963fd41200913860c97bdcd399cb44124db992, same signing
  certificate. Published as GitHub release `v0.28.63-dev`. Not run on a phone yet.

### Android 0.28.62-dev (102) • 98% of scene drawing can go to the graphics chip (2026-12-30)

- Newly eligible for the device: integer texture channels (program variants),
  the integer-one swizzle, and triangles that cross the depth limits or are cut
  by the visible depth range. Refusals and exact rules: `docs/gpu-renderer.md`.
- A texture read that cannot be resolved but can be avoided gets a placeholder
  and a mark. If a pixel does read it, the submission is prepared again without
  that placeholder (`unresolved-read`, `prepared-again`).
- Private scripted replay (reaches the 3D scene, no Vulkan device): 467
  submissions in 902 s, 0 rejections, 1.51 million draws. By eligibility alone,
  98.13% of 4,483 Mpx could go to the device; the same count was 92.08% before.
  Remaining: `varying` 1.64% (128 draws, cause not known yet), small draws
  0.12% (an overcount: without a device no target is ever resident), 64-bit
  global loads 0.08%.
- Still on the CPU: all vertex work, clears, copies and presentation. So this
  version is not expected to reach 60 fps.
- Next: `varying`; clears on the device (a clear now drops the image, and the
  next draw loads it again); global loads; then vertex programs.
- Unmodified CLI `f0ed3feb...` without input, full sandbox run: 607 submissions,
  0 rejections, ended by the time limit. It has no Vulkan device, so it checks
  the reference path only.
- Checks: 625 workspace tests outside the GPU crate and 130 GPU tests, the
  latter also on llvmpipe (checked, lazy, without D24) with silent validation;
  Kotlin unit tests; Clippy exit 0; credential scan; AVD install and
  `vi-scanout`.
- APK SHA-256
  74627821999b2da8e9ddbf578dc56ba9eaa86e06ba2ee1e56b31f3751ed523f4, same signing
  certificate. Published as GitHub release `v0.28.62-dev`. Not run on a phone yet.

### Android 0.28.61-dev (101) • most scene drawing can go to the graphics chip (2026-12-30)

- Now eligible for the device: depth and stencil (D24S8 only for stencil), up to
  four colour targets, sRGB, layered targets, implicit texture levels, volumes,
  cubes, borders, reduction samplers and pixel stores to storage images.
  `docs/gpu-renderer.md` has the exact rules and the assumptions.
- Pixel stores: a store under a guard knows operands set under the same guard.
- A texture that constant propagation proves unread gets a placeholder
  (`texture-unreached`). Anything not proven is still refused to the device and
  drawn on the CPU.
- Still on the CPU: all vertex work, clears, copies and presentation. So this
  version is not expected to reach 60 fps.
- Private scripted replay (reaches the 3D scene, no Vulkan device): 485
  submissions in 902 s, 0 rejections, 1.57 million draws. By eligibility alone,
  93.9% of 4,701 Mpx could go to the device. The guarded stores (1.2%) were fixed
  after that count. Remaining: array reads of other view types 3.0%, integer
  texture channels 1.3%, others under 0.4% each.
- Unmodified CLI `01f18db5...` without input, full sandbox run: 574 submissions,
  0 rejections, ended by the time limit. It has no Vulkan device, so it checks
  the reference path only.
- Checks: workspace tests; device draw tests on llvmpipe (127) in three modes with
  silent validation; Kotlin unit tests; Clippy without errors in the changed GPU
  crates; credential scan; AVD install and `vi-scanout`.
- APK SHA-256
  d48cbab7682b79aadca2a461a4cd178445c47c42809fb0d5c60d2103195a0c70, same signing
  certificate. Published as GitHub release `v0.28.61-dev`. Not run on a phone yet.

### Android 0.28.60-dev (100) • results stay on the graphics chip (2026-12-29)

- Draw results stay in images on the device for a submission and are fetched
  only when something reads them. Later draws sample those images directly, also
  as an array made of several of them. See `docs/gpu-renderer.md`.
- Pixel stores run on the device as extra colour outputs (constant layers only).
- Still on the CPU: atomic maximum with computed coordinates, everything with
  depth, several targets, sRGB, small draws, all vertex work.
- Host evidence only so far. No phone timing of this version yet.
- Checks: 812 workspace tests, 0 failed; device draw tests on llvmpipe (95) in
  three modes with silent validation; credential scan; AVD install and
  `vi-scanout`. Unmodified CLI `5fe20929...` without input, full sandbox run:
  568 submissions in 901 s, 0 rejections, no fault. That CLI has no Vulkan
  device, so it checks the reference path only.
- APK SHA-256
  5ff50516f2c4257e0ce165bedd19e9a2075b0a2fcea762e3824581dca028739f, same signing
  certificate. Published as GitHub release `v0.28.60-dev`. Not run on a phone yet.

### Android 0.28.59-dev (99) • the keyboard opens and shadow maps draw (2026-12-29)

- Software keyboard: library applet creator, storages and interactive sessions
  (`library_applet.rs`), shown as an Android dialog (`KeyboardQuestion.kt`).
- `ngc:u` text filter without a word list: no name is ever refused. We have no
  list and do not claim to filter.
- GPU, needed by the scene after the keyboard: draws of up to 65,536 triangles,
  every depth comparison for depth-only draws, float shadow maps, an unused
  attachment beside a depth target, polygon offset, packed 10/10/10/2 vertices,
  conservative rasterization, line widths and back-face stencil state (inert:
  only triangles are drawn and the stencil test must be off).
- Conservative rasterization follows NV_conservative_raster: every pixel whose
  closed square touches the triangle, attributes at the pixel center. Assumed:
  no snapping of corners to the chip's grid (`conservative-unsnapped`), and
  extrapolated depth is limited to the viewport's range. Refused: triangles
  reaching behind the viewer or where 1/W would not stay positive.
- Polygon offset units are halved, as Mesa's nvc0 implies; unverified on Maxwell.
  This game uses slope 0, units 0, clamp 0, so it does not matter there.
- The 1 GiB budget of a submission now counts held bytes only. Bytes that layered
  draws read and drop again have their own bound of 8 GiB.
- Replay with the private CLI (scripted presses, answers the keyboard): the
  keyboard opens at frame 194; 264 submissions, then a refusal.
- Next: first scene draw, 3,870 indices to sRGB8 with depth writes. Notes:
  `depth-write-with-color`, `probe-fragment-shader-undecoded` (ISET, LOP3 with a
  condition code; the other undecoded words may be data after the exit).
- Checks: 799 workspace tests, 0 failed; device draw tests on llvmpipe with silent
  validation; Kotlin unit tests; AVD install and `vi-scanout`; credential scan.
  The AVD check does not exercise the keyboard dialog with the game.
- APK SHA-256
  71345c89cdf00da485a402b2346fd218aea9e16c1a2f050e15c07a00a33ebc9a, same signing
  certificate. Published as GitHub release `v0.28.59-dev`. Not run on a phone yet.

### Android 0.28.58-dev (98) • the game no longer presses buttons by itself (2026-12-29)

- Bug, reported twice by the user: language and character screens were confirmed
  and left without input. It was ours, present in 0.28.53 to 0.28.57. The answer
  given with 0.28.57 ("it does not", below) was wrong.
- Cause: `services/src/hid.rs` placed the npad LIFOs at 0x30 of each npad entry.
  They start at 0x28 (switchbrew HID shared memory, libnx `hid.h`). Every later
  npad field was also 8 bytes off. The game read our sampling number as its
  button field, so buttons changed all the time, and a real press landed in the
  left stick field. Until 0.28.52 the number never changed, which hid the bug.
- Evidence: a trace of guest reads in the private CLI. The game read 0x31da8 as
  buttons, and it held 0x30e, 0x363, 0x374 ... = our sampling numbers.
- The old tests used the constants of the implementation, so they passed. New
  tests in `hid_memory.rs` and `input.rs` use absolute documented addresses.
- Consequence: game screens described in the 0.28.53 to 0.28.57 sections were
  reached with random buttons, also in runs called "without input". Likewise the
  scripted presses there prove nothing about real button handling.
- Disproved on the way: that `set` command 8 marked the console as a shop demo
  unit. The game calls no `set`/`set:sys` command. `setsys.rs` was still wrong and
  now has separate `set` and `set:sys` services with documented command numbers.
- Check, private CLI: without input the language screen (about 3,760 draws per
  frame) stays from frame 127 to 204, where the test pressed A once; it ends
  within 7 frames. Before, it ended by itself at about frame 145.
- Second run: A once at frame 140. The screen after it (about 3,826 draws) stays
  from frame 199 to 419, the end of the run, with no return to the language
  screen. 0 rejections, no fault. Both runs used the private CLI, which differs
  in `cli/main.rs` only; the unmodified CLI was built but not run.
- Checks: 783 workspace tests, 0 failed; Kotlin unit tests; AVD install and
  `vi-scanout`; credential scan (only the updater's own repository address).
- First phone timings with `shade-<reason>` (0.28.57 log, about 1.0 s per
  frame, frames 301 to 313, ms per frame): stores or several targets 173,
  accelerated draws 146 (device part 109), triangle-vertices 155, small draws 137,
  read-memory 71, publish-draw 42, depth target 24. Next for the device: draws
  with stores or several targets.
- APK SHA-256
  ffb6fe3350a29a48e3f47bb9eb4427dbbfecf5afc1a3631489f788f7fb5bffcd, same signing
  certificate.
- Published 2026-12-29 as GitHub release `v0.28.58-dev`.
- Phone result: buttons work and all 7 presses arrived; the language screen
  stayed until confirmed. The app then stopped at the character name:
  `UnsupportedCommand ILibraryAppletCreator 0`, the software keyboard.

### Android 0.28.57-dev (97) • empty draws end early (2026-12-29)

- Wrong, see 0.28.58: the game did get random buttons, from us.
  User asked whether something presses buttons, because the 0.28.56 game moved on
  without input. It does not: their log has 0 presses and 0 touches until frame
  289, and a server run without any input shows the same draws-per-frame sequence
  (3695, loading, 3762, 3698, 3825, 3720, 3790, 3720, 3841). It then repeats
  about 3780/3720/3840 for the rest of the run. Which screens those are is not
  known from these numbers.
- Short draws run all their vertices together, and a draw whose triangles all
  have no area stops there (1,846,807 draws in one run).
- Server, ms per frame, before (0.28.56, two runs) and after: triangle-vertices
  76 and 79 -> 61. Total time per frame did not measurably improve: CPU shading is
  about 70% of it there and varies between runs. Not yet measured on the phone.
- CPU shading time is split by the reason a draw stayed on the CPU
  (`shade-<reason>`), to choose what moves to the device next.
- First phone evidence for device drawing: see `docs/gpu-renderer.md`.
- Checks: 778 workspace tests, 0 failed; draw tests on llvmpipe with a silent
  validation layer; AVD install and `vi-scanout`; Kotlin unit tests; credential
  scan. CLI: 575 frames in 901 s, 0 rejections, no fault.
- Open: `publish-draw` still runs for empty draws (skipping it would drop input
  pins, needs its own tests); one Clippy error in `crates/opus` (redundant
  condition, older than this version, no effect on results).
- APK SHA-256
  6feb8395e955dba994013e57b97d667a8d9709d74037c7bf800c012619924719, same signing
  certificate.
- Published 2026-12-29 as GitHub release `v0.28.57-dev`.

### Android 0.28.56-dev (96) • presses arrive in order (2026-12-29)

- Phone, 0.28.55, user's words without a log: the screen is right, the key
  mapping seems wrong, and the delay is too long to tell what a button does.
- Button bits, labels and gamepad keys were checked and are right. The fault was
  that all taps made during one long frame reached the guest as one chord
  (down then A became down+A). `services/src/input.rs` now replays every press
  and release in order, 3 frames down, 2 frames up before the same control
  again, at most 8 waiting. Real chords stay chords. `PadInput.kt` keeps the
  order between two native calls. That this explains all of the report is likely,
  not proven.
- The app shows SENT / GAME SEES / GAME GOT ... n pictures ago, and the time per
  picture. The log has `Game got A at frame n`.
- The delay itself is unchanged: about 8 frames per press. It needs faster frames.
- Checks: 777 workspace tests, 0 failed, Kotlin unit tests. AVD: installed,
  `vi-scanout` passed; the new status text was not looked at on a screen.
  Scripted game run (195 frames, presses at 110, 135, 165): 0 rejections.
- APK SHA-256
  3309564cc82f6c394e40928dfaea9a2808c78902589bc71786c734a4ce30b373, same signing
  certificate, `verify_gpu_apk.py`.
- Unmodified CLI without input: 601 frames in 901 s, 0 rejections, no fault
  (0.28.55: 726). Single runs on a shared server; the cause of the difference was
  not looked into.
- Published 2026-12-29 as GitHub release `v0.28.56-dev`.

### Android 0.28.55-dev (95) • first draws on the graphics chip (2026-12-29)

- Large colour-only draws can run through Vulkan; everything else, and anything
  the device refuses, is drawn on the CPU as before. See `docs/gpu-renderer.md`.
- Seven textured and blended scenes: 0 wrong pixels on llvmpipe (validation
  layer silent) and on the AVD's SwiftShader. These are our scenes, not the game.
- The smoke sandbox forbids writable executable memory, so llvmpipe cannot run
  there. No game draw has run on any device yet; the phone's self-check decides.
- Game census (diagnostic build, 195 scripted frames, device always refusing):
  3,025 eligible draws of 488,298. Large draws declined: stores or several
  targets 1,671, depth target 1,441, depth test 262, others 256. Exit 0, 0
  rejections, so the CPU fallback works.
- Checks: 773 workspace tests, 0 failed. AVD: installed, `vi-scanout` passed.
- APK SHA-256
  53c4b98c042d0ba4223832f682e23eaaa383f3987b8f2dd8c7109eec91fc8578, same signing
  certificate.
- Unmodified CLI without input: 726 frames in 901 s, 0 rejections, no fault. The
  earlier `unsupported-command` did not occur, so its cause is still unknown.
- Published 2026-12-29 as GitHub release `v0.28.55-dev`. Not run on a phone yet.

### Android 0.28.54-dev (94) • BC7 textures, faster pixel shading (2026-12-29)

- Portraits: the old BC7 decoder handled only mode 6 correctly. `texture/src/bc7.rs`
  decodes all eight modes; 32,768 blocks equal llvmpipe's output bit for bit
  (`tools/bc7-reference`).
- Speed: a 144-instruction full-screen sharpening filter used half-precision
  instructions, bit-field extracts and integer texel fetches that ran one pixel
  at a time. They now run for 16 pixels at once, as do reads of R8, RG8, R16F
  and R32F images (a full-screen pass that reads three of them). Randomized
  tests compare each with the one-pixel definition.
- Scripted run of 195 frames in the sandbox: 377 s before, 234 s after the first
  part; pixel shading 241 s to 108 s. Single runs.
- Unmodified CLI without input: 637 and 676 frames in 900 s, 0 rejections
  (0.28.52: 409 in 901 s).
- Open: a third such run (a build that differs only in the fault message) stopped
  after 347 frames (466 s) with `unsupported-command`, a service command we lack.
  Which one is not known; the CLI now prints `display fault_service=... command=...`
  and the phone log has it in the fault text.
- Checks: 764 workspace tests, 0 failed.
- APK SHA-256
  b111e363c7f7d1e83e6bd30c7708c16f7da63ade958dfa677d9d0ca60077493b, same signing
  certificate, `verify_gpu_apk.py`. AVD: installed, `vi-scanout` exact pixels
  passed; the game was not run there. Not tested on a phone yet.
- Published 2026-12-29 as GitHub release `v0.28.54-dev`.
- Next: all drawing is still on the CPU. Playable speed needs guest draws on the
  phone's GPU (SPIR-V from `translate.rs`, images kept on the GPU).

### Android 0.28.53-dev (93) • input reaches the game (2026-12-29)

- Phone result for 0.28.52: clean, 133 frames in 300 s, stuck at language
  selection because no input reached the guest.
- Two causes. Host buttons were never written to HID shared memory, and
  `svcMapSharedMemory` gave the guest a one-time copy. `services/src/input.rs`
  now samples pad and touch every 4 ms of guest time. A press stays visible for
  at least 3 queued frames (or 1 s) because frames are slow. The app shows
  "GAME SEES ..." for what the guest can read, and the log has presses/touches.
- `layered.rs` handles triangles that cross the depth planes or have w <= 0,
  with edge functions in homogeneous coordinates. Register 0x193c decides
  whether pixels outside the depth range are removed or clamped. Clamping is
  supported for geometry clip modes 2 and 4, others refuse (`clip-*`).
- IPC totals at the same frame vary between runs by up to 80%. They are not
  evidence that the game reacted to a press.
- Host evidence, from private CLI builds with scripted presses (sandbox, 901 s
  limit). Without input every frame from 131 to at least 232 averages 3,762
  draws. With A at frame 135 that ends by frame 143-149 and other screens
  follow to frame 423. Two runs, 407 and 423 frames, 0 rejections. The content
  of those screens was not looked at. A press takes about 8 frames to show.
- Checks: 760 workspace tests, 0 failed. The unmodified CLI was not run again
  after the clamp change; it differs from the test builds only in `cli/main.rs`.
- APK SHA-256
  abdc54c96ccd66f41dcc71357dfc42b14752718bcc6567a364c6f529b9506f82, same signing
  certificate, `verify_gpu_apk.py`. AVD: installed, `vi-scanout` exact pixels
  passed; the game was not run there.
- Phone: input works. The user reached character creation; text, layout and
  background are right, the eight portraits were colour noise (BC7, see above),
  and it is far too slow to play.
- Published 2026-12-29 as GitHub release `v0.28.53-dev`.

### Android 0.28.52-dev (92) • transform feedback (2026-12-28)

- The refusal after about 266 frames was BEGIN(points) with rasterization off:
  432 vertices captured into three buffers. `gpu/src/stream_out.rs` holds the
  registers (clb197.h `SET_STREAM_OUT_*`), `Prepared::capture_points` in
  `methods.rs` runs the vertex program 16 vertices at a time and queues the
  outputs with the rest of the batch, so a refused batch changes nothing.
- Trial mode only. Refused: overflow, rasterized capture, other streams,
  ordinary draws while capture is on, reading or overlapping its own output,
  a shader-visible vertex ID that differs from the array index.
- STREAMING_BYTE_COUNT reports return the write pointer, per buffer.
- The capture shader also needed BFI (all four forms) and XMAD with a constant
  addend. The new SPIR-V for them has no device check yet (`EMU_FRAG_RUN` unset).
- Vertex attributes now decode 8- and 16-bit normalized, scaled, integer and
  half-float formats.
- Checks: 747 workspace tests, 0 failed. CLI `1708cf63...`, full sandbox run:
  409 frames queued and resolved, 0 rejections, 3,718 captures (3.0 s total);
  it ended at the 901 s time limit. First frame at 44.1 s, then about 2.7 s per
  frame towards the end, about 82% of preparation time in pixel shading.
- APK SHA-256
  a4ba89fc32096cfeba5a0dc012aeaa0f566feb9d3418a9878bf12fddad277a23, same signing
  certificate; 48 Android unit tests, `verify_gpu_apk.py`. AVD: upgrade 91 to 92
  installed, `vi-scanout` exact pixels passed; the game was not run there.
- Published 2026-12-29 as GitHub release `v0.28.52-dev`; anonymous download has
  the same SHA-256. The tag points at the older public source.
- Phone: see 0.28.53 above.

### Android 0.28.51-dev (91) • faster frames (2026-12-28)

User asked for faster frame generation so they can test more often.
All changes keep results identical; nothing is skipped or approximated.

- CPU: decoded-instruction pages and paged memory lookups
  (`a64/src/decoded.rs`, `memory/src/pages.rs`).
- Shading: 16 pixels at a time (`shader/src/batch.rs`, `gpu/src/shade.rs`),
  including texture sampling, surface stores (logged, then applied in pixel
  order) and the three vertices of a triangle. Anything the batch cannot do
  runs again on the sequential path, which stays the definition.
- Textures decoded by earlier draws are reused only if the raw guest bytes are
  equal. Pixels are placed directly instead of sorted.
- Differential evidence: a private build ran every real draw sequentially and
  batched: 58,496 triangles (880 with pixels, 208 blended, 80 with stores),
  357 MB of output, no difference.
- Drawing time per submission, host with x86-64-v3, stopped at 70-76 s:
  before texture batching about 2.2 s, now 0.80 s. First frame about 44 s (202 s before
  the CPU work); 38% of guest instructions before it are two table-lookup loops.
- Checks: 742 workspace tests, 48 Android unit tests, `verify_gpu_apk.py`,
  same signing certificate.
- The shared report now includes earlier app runs and phase timings.
- APK SHA-256
  784c171ffa5ca9d5fb539eb5a86b50cc84a8c4ef2dd65bb84c28aa3b0524a9ce.
- Unpatched CLI (`5cd122c1...`), full sandbox run: 268 frames in 549.5 s
  (previous build: 245 in 772.4 s), first frame queued at 45.4 s; other builds
  ran at the same time. Two refusals `UnsupportedMethod`: BEGIN `0x1618` with
  value 0 after 266 resolved frames. A diagnostic build showed that this is
  transform feedback, not visible points: rasterization is off and the vertex
  shader's outputs are captured in memory (see the entry above).
- AVD: installed; `vi-scanout` exact pixels passed.
- Not measured on a phone yet.

### Android 0.28.50-dev (90) • published for a phone test (2026-12-28)

User selected "Start on the Android app now". User then approved and ran
the publish to files.algosculptor.com (APK only, no ZIP); the download hash
matches. Phone evidence: the user reported seeing a picture and that frames
take very long. A log report arrived later (realme RMX5061, MT6989, Android 17,
build 0.28.50/90): 22 minutes, 139 frames queued, resolved and submitted, 0
rejected, 0 failed, 289,566 draws, 595-1114 MiB. About 10.7 MIPS before the
first frame, which came at 348 s active; then 3-11 s per frame. No crash or
rejection. No screenshot; picture correctness not established.

- Imported packages run through `emulator_program_run_v1` (time- and
  budget-bounded, stops at a queued frame) instead of 4096-step slices.
- `emulator_program_start_v2` takes an experimental flag. The app setting
  "Experimental game rendering" is on by default and permits the labelled
  trial assumptions listed below; off stays strict. Progress reports the first
  rejection, the assumptions used and resident memory.
- Checks: 731 workspace tests, 66 android-ffi tests, 47 Android unit tests,
  `verify_gpu_apk.py --main-app`, same signing certificate as 0.28.49.
- Same core, CLI `b87fffc8`: 218 queued / 218 resolved / 142 varied, no
  rejection, 4.678e9 steps, stopped at the 900 s limit. Picture correctness
  is still not established.
- Speed estimate only: at the ~11 MIPS seen on phone code 88, the first queued
  frame (~3.48e9 steps) is roughly five minutes away.
- rustfmt passes. Clippy 1.85.1 stops on one deny-by-default lint, a redundant
  but behaviour-neutral condition at `crates/opus/src/celt/mod.rs:921`; with
  that lint allowed, the workspace has warnings only.
- APK SHA-256
  36b1f75de6f3c862e020f754e9124b2d2a9844fbf7008ac1e58e379439d1dbfe.
- AVD: replica of `shared-api35`, software CPU (no KVM), timeout multiplier 20.
  Installed fresh, library and settings opened, `vi-scanout` instrumentation
  passed with exact pixels. `runPackage` is exported for both ABIs but was not
  executed on Android; no NSP was run there. Upgrade from 89 not tested.

### Layers 88–131 • first GPU frame accepted; it is legitimately flat

88 (`8390fb57`) confirmed `cb-idx-even`, `cb-prev-nonzero`, `cb-next-nonzero`,
`tex-handles-2-3`, `tex-preds-0` (entry block, byte offset 8).
89 returned zeros for trial-only `handle == 0 && TIC[0] == 0` sampled reads
(`experimental-null-tic: 4`), keeping strict `capture_view` rejecting
`tic-layout`. All 480 adjacent `cb[2]` checks failed `pool-range`, confirming
non-handle neighbors. `prepared` jumped 44 -> 51 (+7 dual-output blended
draws). Draw 52 stopped at `first-vertex-blocked` / `blocked-i2i` with
`I2I: 3` (`conv-abs: 1`, `conv-cc: 1`, `dst-s32: 2`, `dst-u32: 1`),
`I2F: 1` (`to-f32`, `zero-round`), `ISET: 1`, `CSETP: 1`.
90 added `I2I` `abs`/`neg`/`cc` (width 32 only; clearing `s.carry` on `cc`),
exact `I2F` rounding modes 0..=3, and plain `ISET` in the scalar interpreter
while keeping `translate.rs` rejecting unlowered forms. All `I2I`, `I2F`, and
`ISET` blockers vanished at draw 52; `CSETP` is now the sole undecoded
instruction in draw 52's vertex shader (`51` prepared, `0` resolved).
91 (`9a3fde25`) classified draw 52 `CSETP` (`0x50a0`): `bop=AND`, `guard=PT`,
`c=PT`, bits `20..38`/`43..44`/`47`/`48..50` all zero, test in `8..12`
(`1..=15`).
92 decoded `CSETP` (`0x50a0`), clearing `shader-undecoded` across all 7
vertex candidates (`51` prepared, `0` resolved). Draw 52 now stops at
`id-probe-blocked` (`VertexCandidate: {"unsupported": 1}`,
`uses-instance-id: 1`, `uses-vertex-id: 1`).
93 (`978fe18f`) pinpointed `vtx-csetp` / `vtx-csetp-13` (`NEU`) at draw 52.
94 cleared `CSETP` execution across all 7 vertex candidates (`zero-input-exit: 7`);
draw 52 then hit `id-probe-texture` because `VertexIds` lacked texture callbacks.
95 cleared vertex texture execution across all 7 vertex candidates
(`zero-input-exit: 7`); draw 52 then hit `id-probe-degenerate` (zero-area
triangle) with no extra null-TIC reads.
96 skipped zero-area triangles in `layered::raster` (trial only);
`degenerate-point: 160` (`degenerate-skipped: 160`). `prepared` jumped
51 -> 130 (+79 draws), `shader_summary` cleared to `{}`, then hit
`Capacity` (`layered-budget: 1`) against the old 256-launch / 192 MiB cap.
97 raises trial-only `ExecutionLimits::channel()` to 8192 launches /
1024 MiB / 262144 spans (production/Android unchanged) and splits
`layered-launches` vs `layered-bytes`. `prepared` jumped 130 -> 3659
(`degenerate-point: 7200`, `degenerate-skipped: 7200`, `shared-level: 3600`,
`blend-disabled: 8`), stopping at draw 3660 with `target: 1` /
`invalid-slice: 1` (`disabled: 1`, `no-depth-target: 1`,
`only-target-zero: 1`, `later-array-draw: 35`, `later-other-format: 33`,
`later-rgba8: 2`).
98 adds trial-only diagnostics for the no-color/no-depth `invalid-slice`
state (`mask`, `rt_layer`, mid stages, target slots, frag store/kill bits)
and names `later-other-format` values in `census_rest`. Confirmed draw 3660
has all 8 CT slots disabled (`no-target-all-ct-disabled: 1`), `ZT_SELECT=0`
(`no-depth-target: 1`), stale nonzero mask, clean mid stages, single RT
layer, and no frag store/kill bits; remaining 35 draws are `rgb10a2` (32),
`rgba32-float` (1), and `rgba8` (2).
99 routes trial-only all-CT-disabled + `ZT_SELECT=0` draws through the
existing `masked_rect` path (still running the fragment shader and failing
closed on unconfigured stores) and splits `0xd1` vs `0xdf` in `census_rest`.
Draw 3660 entered `no-target-all-disabled` and hit `masked-rect`;
remaining 35 draws are `0xd1` (`A2B10G10R10_UNORM`, 32), `rgba32-float` (1),
and `rgba8` (2).
100 adds `profile_rect` diagnostics on `masked-rect` and implements
`RGB10A2_UNORM` (`0xd1`) in `clear.rs` (excluding legacy `draw_target`,
unit-tested). Confirmed draw 3660 failed `masked-rect` due to
`rect-clip-w-over`/`rect-clip-h-over` with `rect-scissor-on`.
101 adds `ColorRegisters::masked_rect` (intersects oversized surface clip
with scissor/viewport clip; `coverage-budget` still bounds pixels) for
trial-only `no-target-all-disabled` draws, and implements `RGBA32_FLOAT`
(`0xc0`, 16 bpp) via `fragment_bytes` (unit-tested). Draw 3660 passed
(`prepared: 3660`); draw 3661 (`rgba32f: 1`) stopped at `blend: 1`
(34 draws left: `rgb10a2` x 32, `rgba8` x 2).
102 extends `blend.rs` / `draw.rs` / `layered.rs` / `methods.rs` with
strict separate-alpha blending for `Rgba32f`, `Rgb10a2`, `Rgba8`, and
`Bgra8` (unit-tested) plus trial-only blend rejection diagnostics.
Draw 3661 reported `blend-op-add`, `blend-aop-add`, and all four blend
factors known, rejected solely on `blend-sep-none` (`0x1e00` unwritten).
103 accepts `sep == None` when explicit alpha eq/factors match RGB
(exact regardless of `0x1e00` state, unit-tested) and logs exact factor
names if RGB and alpha differ. Draw 3661 reported `blend-alpha-differs`
with `src=SRC_ALPHA`, `dst=ONE_MINUS_SRC_ALPHA`, `asrc=ZERO`, `adst=ONE`
(alpha-preserving blend; `0x1e00` unwritten).
104 assumes `0x1e00 = 1` strictly under `trial()` when `regs[0]` is
absent and all three explicit alpha registers (`0x1e10..=0x1e18`) are
populated, logging `assumed-blend-separate` (strict `decode_for`
unchanged). Draw 3661 cleared `blend` and stopped at `format: 1`.
105 (`3b78ec3b`) shares one `export_channels` table between primary and
secondary outputs, adding `RGBA32_FLOAT` / `RGB10A2_UNORM` (end-to-end tests
incl. FP32 alpha-preserving blend). Draw 3661 rasterized, then stopped at
`DrawInputFeedback` (`texture-feedback: 1`).
106 (`8479fddc`) tracks sampled texels relative to the running fragment's
own output. Only a level with identical base/stride/block height/texel size,
read solely at the fragment's own coordinate with single coverage, is
accepted (`own-texel-feedback`). All other self-reads still fail, tagged
`feedback-*`. Draw 3661 prepared; 3662 (first of 32 layered `rgb10a2`
volume draws) stopped on an undecoded break instruction.
107 (`0560480c`) decodes `PBK`/`BRK` with one typed control stack: `SYNC`
and `BRK` each take the innermost entry of their own kind and drop what is
above it. Like `SSY`, a push has no predicate, so slot values 0 and 7 are
accepted; a first build that required 7 regressed draw 19 (`shader-sync`).
Draw 3662 then stopped at `pixel-nonfinite`.
108 (`a5abe39c`) honours the FMZ mode of `FMUL`/`FMUL32I`/`FFMA`, which was
decoded but silently ignored (`0 * inf` gave NaN instead of 0), in both the
interpreter and SPIR-V. Rejected non-finite pixels are replayed to tag the
first operation producing infinity/NaN. The draw still stopped: the NaN
arrived in constant bank 3 (0x5c0/0x5c4), written by guest CPU code from
one `fdiv` 0/0, the libm invalid-domain result.
109 (`b3bccd6e`) fixes the cause: the A64 interpreter had `FMSUB` and
`FNMADD` swapped (bit 15 alone is `a - n*m`, bit 21 alone is `-a - n*m`),
and a test word encoded the same mistake. All four forms are now checked
against LLVM encodings in f32 and f64. `prepared` 3661 -> 3692.
Draw 3693 is instance 31 of a 32-slice `rgb10a2` volume whose vertex shader
adds 1 to the instance ID, so it exports layer 32, one past the end.
110 (`e65fef87`) assumes, under `trial()` only, that such a layer selects
layer 0 (`assumed-layer-zero`). Direct3D specifies this; it is NOT verified
for Maxwell. The fragment shader reads the layer back, and that value is
unknown after a redirect, so the draw is refused with `pixel-layer`.
111-113 (probes, `d289287b`) show the shader computes `(layer - 1) / 31`
for a 32x32x32 colour table, and that only one view of the volume exists.
114 (`96016ce2`) lets the fragment read back the exported layer, trial only
(`assumed-layer-readback`, NOT verified). `prepared` 3693.
115 (`5163d880`) adds block-linear 3D textures and 3D `TEX` (LZ/LB) with
trilinear filtering. Draw 3694 then hit `layered-input-spans`: a per-pixel
descriptor diagnostic pinned memory about 2.7 million times.
`2093c028` runs it once per binding: `prepared` 3695, all draws. The table is
sampled at slice 2.985, close to the 2.975 expected for black if slice equals
exported layer. This supports the layer-zero redirect but does not prove it.
116 (`822e22e1`) names every rejection category and the stopping method:
`SemaphoreOperation`, mode `0xf002` (REPORT_ONLY, no counter, four words).
117 (`b14fa0e4`) accepts that mode under `trial()` with a zero counter value
(`assumed-timestamp-report-zero`, value NOT verified).
118 (`cabce5e3`) accepts DECOMPRESS_SURFACE / DECOMPRESS_ZETA_SURFACE as
no-ops with reserved-bit checks (fields from NVIDIA's public clb197.h),
since attachments here are never compressed. Result:
`recorded_rejections=0 draws=3695 clears=71 queued=1 resolved=1 varied_rgb=0`.
`492e73e8` classifies each draw's output (class only, no pixel values): depth
is all zero, the HDR scene is all zero, the colour table is varied, and the
last two `rgba8` draws are flat. The game drew no scene in this frame, so the
flat image fits its inputs. 711 tests passed.
The runner budget was then raised (20e9 steps, 900 s) to look past this frame.
`dd955f4b` and `7e012b20` accepted 31-32 identical flat frames, then refused one
indexed draw: first for the depth bias registers (inert while 0xdc8 is off),
then for 0x193c. `29d75a4a` identified it: 6 indices, 16-bit, triangle list,
into the final RGBA8 image, with vertex attributes. That shape fits a logo or
sprite, but its content has not been seen. `27e9d49f` accepts the clip modes
that only remove geometry the vertex volume check already rejects; the draw
then stopped on `R2P` with modifier bits outside the first decoder form.
Added R2P (masked predicate write, byte selector; the CC form is refused).
Speed work, no change in results: decoded-program cache checked against the
exact bytes, triangle bounding box, block index over pending writes (each
constant read used to scan all of them), per-triangle constant cache.
**Phase 1 gate: NOT met.** The first frame arrives at step 3.483e9. The first
submit was accepted with a flat image; the first refusal comes later, and no
frame has been seen by a person. No release.

### Layers 119–131 • first frames whose pixels are not all one colour

All results below come from the private runner, as aggregates only.

| Build | Change | Queued / resolved / varied | Rejections | Next blocker |
| --- | --- | --- | --- | --- |
| `65ff76dd` | BC1, BC3, BC7 textures | 33 / 31 / 0 | 1 | `tic-bc4` |
| `782024a4` | BC4, BC5 textures | 84 / 82 / 0 | 2 | `pixel-constant` |
| `0d3baa1b` | LTO; 1024 constant words per draw (was 128) | 128 / 126 / 50 | 2 | vertex `LDG` |
| `f101fcac` | vertex global loads; threaded fragment shading | 107 / 105 / 29 | 2 | `BRX` |
| `a716367b` | `BRX` | 128 / 126 / 50 | 2 | `pixel-texs` |
| `118d8c64` | diagnostics only | 128 queued | 2 | `TEXS` kind 7 |
| `6146e7e1` | `TEXS` 2D-array kinds 7 and 8 | 128 / 126 / 50 | 2 | second instance of an indexed draw |
| `ecab912c` | later instances of explicit indexed draws | 130 / 128 / 52 | 2 | `HFMA2` |
| `73be6e5f` | `HMUL2`/`HFMA2`/`HADD2_32I` | 129 / 127 / 51 | 2 | live `TLD4` |
| `b9a353df` | `TLD4` | 131 / 129 / 53 | 2 | another texture opcode, probably `TLD4S` |
| `4697e3ee` | `TLD4S` (plain form) | 129 / 127 / 51 | 2 | pixel program step limit |
| `ccf2a5cf` | 65,536 steps per pixel, 4e9 per triangle | 218 / 218 / 142 | 0 | none; stopped by the 900 s limit |

- `ccf2a5cf` is the first run with varied frames and no rejection (4.67e9
  steps, 902 s). It still used the trial assumptions listed here, and nobody has
  looked at a frame, so correctness of the picture is not established.
  `rustfmt` now passes on the whole workspace (2026-12-28).
- The gather texel order (`TLD4`, `TLD4S`) comes from the public convention, not
  from the encoding evidence. Offset, compare, array and half forms refuse.
- Frame counts differ between runs because the guest follows wall-clock time,
  and a run ends shortly after its first refusal. They are not a regression
  measure.
- `varied_rgb` only says that the pixels of a queued image are not all equal.
  Nobody has looked at such an image, so it does **not** show a correct picture.
- Those frames rely on trial-only assumptions that are not verified on
  hardware: `assumed-layer-zero`, `assumed-layer-readback`,
  `assumed-timestamp-report-zero`, `assumed-base-zero`, `assumed-vertex-b`,
  `assumed-z0-w1`, `assumed-blend-separate`, `experimental-array-border`,
  `experimental-null-tic`, `assumed-array-of-one`.
- `crates/gpu/src/shade.rs` shades large triangles in row bands on up to eight
  threads. Workers see only frozen inputs; the calling thread resolves misses
  through the same bounded reads. Any failure repeats the triangle
  sequentially, so refusals are unchanged. Draws with surface stores stay
  sequential. `with_shading_threads` fixes the count; the whole GPU suite also
  passed once with three threads forced on every triangle.
- `BRX` (register form) resolves its target while running and extends the
  graph with observed targets only (`Cfg::with_target`). Bad targets are
  refused, and the SPIR-V translator still refuses the instruction.
- rustfmt passes and Clippy 1.85.1 reports no errors; about 130 style warnings
  remain, mostly in crates that predate this work.

### Layers 83–85 • independent blending

83 found blending on slot two. Added separate ordered blend runs per
attachment. Synthetic two-launch test verified replacement on zero
and accumulation on two, with precommit isolation. 698 tests passed.
84 accepted dual output then stopped at tic-layout, draw 45, no frame.
85 adds aggregate classification of the invalid texture header.

### Layers 80–83 • two color outputs

80 reached 44 prepared draws after extended arithmetic, then rejected
draw 45. 81 found a full mask on target one but no adjacent pair.
82 verified RGB11F targets at slots zero and two, both individually
valid. Added bounded identity routing for two distinct color outputs
including disabled gaps, independent mask checks, format conversion and
atomic alias rejection. 698 tests passed, including mixed output widths,
sparse SPH exports, missing outputs and physical overlap. 83 checks
the game with both outputs enabled only if both blends are disabled.
No frame on 82. Still using --experimental-array-border in addition to
--experimental-layered for all these downstream trials.

### Layers 78–80 • extended loads and arithmetic

78 passed both conversions then hit live LDG. 79 completed four
distinct global reads in draw 26 then hit pixel-unsupported. Global
loads use the existing projected snapshot and feedback checks with a
4096-range cache per triangle. Added scalar IADD.CC and IADD.X, checked
carry and no-borrow chains and disabled liveness shortcuts for these
variants. 697 tests passed. Layer 80 tests this hypothesis and specific
failure labels, prior to the conservative liveness edit. No frame on 79.

### Layer 77 result and 78 trial • wide conversion

77 compared two different reports, enabling draw 26. First failure
was unsigned 64-bit integer to double, also undecoded F2F. Added scalar
nearest-even integer register pair to double and double to f32. No
SPIR-V lowering. 695 workspace tests passed including double rounding,
high words and rejected misalignment/modifiers. Layer 78 replays this.
No frame on 77.

### Layers 75–77 • conditional rendering

With --experimental-array-border, 75 prepared 25 draws including the
10-triangle indexed read-only depth launch. 76 identified precisely
three SET_RENDER_ENABLE registers and mode RENDER_IF_NOT_EQUAL at draw
26. No draws committed, one pending queue, zero resolved. Experimental
3D draws and clears now compare ordered, pinned 64-bit report values at
offsets 0 and 16, excluding timestamps. Mode 2 remains unsupported.
694 workspace tests pass including same-batch projected releases, high
words, rollback, missing operands, invalid modes and suppression. Layer
77 tests the comparison. No release.

### Layers 72–74 • indexed depth draw

72 reached 24 prepared draws with blending and the experimental array
border. 73 identified indexed 16-bit triangles, active F32x2 stream zero,
constant-color enabled, color disabled, packed GEQUAL depth. Base vertex
not explicitly set. 74 refused depth-target because writes were disabled.
The experimental path now supports bounded indices and vertex words
through projected reads, stream-zero limits, explicit GEQUAL for writable
packed targets, and read-only testing. Zero base is a logged assumption.
The staged implementation in 74 predates the passing-counter correction.
75 probes the read-only path. No displayable frame or release.

### Layers 69–71 • strict versus experimental evidence

Layer 69 with corrected registers hit a negative neighbor at the first
pixel in draw 22. Strict checks still reject this. To inspect only
downstream behavior add --experimental-array-border to the command
above. This opts into a robust boundary policy on fully materialized
array views. Never infer hardware correctness or a frame from this.
Layer 70 counted 4470 border fetches, prepared draw 22 and reached
RGB11F blending. Layer 71 identified independent target-zero ADD,
source ONE and destination ONE_MINUS_SRC_ALPHA. Layer 72 tests ordered
blending with that experimental policy. No game draws committed.

### Layers 67–68 • TLDS scalar packing correction

At the first pixel, the previous X operand was float-like and out
of bounds. All 15 loads had an aligned second source and the unused
second lane came from integer conversion. Independently compiled
synthetic tex.a2d.v4.u32.s32 with NVIDIA ptxas for sm_52 in /tmp/emu-ptx.
Confirmed layer in A, XY in B and B+1. SUST uses contiguous X,Y,layer.
Corrected TLDS and poisoned the unrelated register in the test.
691 workspace tests passed. Layer 69 tests the correction without
coordinate substitution. No frame as of layer 68.

### Layers 65–66 • draw 22

65 prepared 21 draws and performed the staged max reduction, then
hit a live TLDS array load. 66 selected a valid array slice but failed
the XY bounds check. One frame queued, zero resolved. Added scalar
TLDS.LZ array decoding and per-layer view caching with independent
read flags, integer R32 bit preservation and strict XY/layer checks.
691 workspace tests passed. Verify Maxwell register packing before
assuming any out-of-bounds behavior. Layer 67 logs aggregate edge
categories only.

### Layers 63–64 • unsigned maximum surface reduction

The blocker on draw 21 is register-bound SURED.D.MAX 2D array with
ignore bounds, default unsigned type and no additional flags. No KILL
was observed there. The experimental implementation folds equal-address
maxima across invocations and primitives, then reads previous staged
R32 contents before producing transactional writes. Ordinary overlapping
stores remain invalid. Tested discard ordering, unsigned comparison,
coalescing and rollback. 689 workspace tests passed. Layer 65 tests the
implementation against the private dump. Keep all frame gates in place.

### Layers 60–62 • draw 21

Layer 60 verified draw 20 staged R32 writes. Layer 61 identified HADD2
and HSETP2 in the next pixel shader. Layer 62 passed decoding after
adding scalar packed addition and comparison, then hit masked-store.
The diagnostic repeats the first unknown family in its fault label.
81 shader tests passed. One queue pending and zero resolved frames.
Next identify the new memory effect, preserving transactional failure.

### Layer 59 • transactional surface stores

The register-bound store probe reached a non-float R32 2D array.
The scalar interpreter now stages typed stores in the experimental
masked path. Supports bounded unmipped block-linear arrays with
R32 integer/float, R16/RG16/RGBA16 float and R11G11B10 float.
Rejects invalid descriptors, overlapping physical writes, unknown forms,
feedback and excess spans. 686 workspace tests passed with lavapipe,
including masked R32 commit, late rollback, bounds and register tests.
The game probe itself still refused the submission. Layer 60 runs
the implementation. No Android or visible frame claim.

### Layers 54–58 • draw 20, no frame

Layer 54 localized a missing pixel varying to a depth-rejected sample.
55 moved eligible side-effect-free depth rejection ahead of shading.
Draw 19 produced no writes under experimental Vertex B and Z0 W1
assumptions. The varying remains unresolved for passing samples.
56–57 separated masked color output from Z-pass counting and found
memory effects. Layer 58 identified three register-bound typed RGBA
2D array surface stores. At the step cap 19 draws prepared, the
submission still failed atomically, one pending queue and no resolved
frame. 682 workspace tests passed including synthetic tiled addressing.
Next validate the surface descriptors and stage writes transactionally.

### Layers 49–53 • experimental texture reads

Layer 49 isolated the 32 MiB texture cache limit. Layer 50 reused one
level across bindings and raised only the experimental texture cache to
64 MiB within 192 MiB total. Layer 51 passed sRGB conversion, then hit
the per-view mip budget. Layer 52 loads levels on demand, with a 16 MiB
per-level bound, and reached a missing pixel input on draw 19. 558e604
also shares the feedback flag across views. Layer 53 adds primitive ID,
covered single-sample centroid and equal-value flat inputs with more
specific failure categories. 679 tests passed. No visible frame yet.

### Layers 45–49 • draw 19

The repository moved to /home/uagent/projects/emulator. Layer 45 reached
the packed NOT_EQUAL depth test then IADD32I. Layer 46 with ef5c7de
passed that instruction. Layer 47 isolated G8R24 or G24R8. Layer 48
with 3e3d34e passed format validation but hit the texture budget.
Shared the depth snapshot within a launch and separated the 32 MiB
texture and depth cache limits while retaining the overall transaction
cap. Layer 49 ran the first version of accounting. The revised version
uses explicit snapshot types. 675 workspace tests passed with lavapipe.
No active array load or computed branch support. Recheck on actual
execution before inferring anything from static shader counts.

### Layer 34–41 • experimental, still zero frames

Narrowed XMAD decoding and added ISETP, IMNMX and BFE with interpreter
and Vulkan differential tests. Layer 34 reached 17 prepared draws without
using edge substitution. Layers 35 onward omit --experimental-edge-zero.
Earlier depth edge failures no longer reproduce. Second submission still
rolls back atomically at draw 18. A guarded condition-code branch without
a proven flag source now traps if executed in the pixel trial. Dynamic
constant loads check bounds and alignment. 666 workspace tests passed.
Layer 40 reported an I2I decode failure. Check reachability before
inferring a shader mode from the opcode census.

Layer 41 identified unsigned 16-bit destinations. 12b9d19 implements
unsigned narrow I2I and F2I, LOP3 and CFG padding checks. 669 workspace
tests passed with lavapipe. Removed the obsolete adjacent depth fallback
and its CLI flag after several runs without it. 668 tests now pass
(two probe tests replaced by one trial unwind test), plus 6 inbox tests.
Layer 42 checks whether the failing stream has valid scheduling controls.

Layer 42 passed shader graph construction, then rejected a texture
descriptor during eager capture. Layer 43 with demand loading and
additional uncompressed formats reached pixel-discard and classified
16 TLDS plus one KIL. cacac80 adds scalar discard. Keep condition-code
tests unsupported and disallow undeclared active discard. Layer 44
classifies TLDS variants. Signed offset scalar loads now implemented
in interpreter and SPIR-V, 671 workspace tests passed including lavapipe.
No new phone build or frame proof.

Layer 44 prepared 18 draws and rejected draw 19, RGB11F with packed
depth selected. The 16 TLDS are full-width array loads, unsupported if
executed. Preparing draw 18 does not prove those loads work or that any
visible pixels survived. Layer 45 adds a non-writing depth test for
single-slice color targets using the ordered pre-launch snapshot with
feedback checks. 672 workspace tests passed including all comparisons,
both stencil placements, invalid coordinates and truncated buffers.
Still experimental with assumed Z/W. No release.

The strict renderer still requires explicit position and stage state.
The layered trial assumes Vertex B and Z=0/W=1 for the first six
procedural layered triangles. Never use those assumptions as strict
evidence. Layer9 prepared six experimental draws and attempted ten
color and five depth clears before Capacity. No transaction committed.
Masked packed depth/stencil and combined clears are now atomic. Full-mask
writes need no destination read. Added B197 control validation. 639
workspace tests passed before changing the aggregate trial budgets.
The headless experiment now allows 192 MiB, 256 launches and 32768
aggregate pin spans. Production and per-mapping limits stay unchanged.
Kernel conflict checks retain the 4096 range limit with exact coverage
merging. A rejected trial now falls back to a register-only census.

Layer10 at 3.55B passed capacity with the larger experimental budgets.
Next refusal is a depth-only procedural triangle after ten color and
five depth clears plus six trial volume draws. One pending VI buffer,
zero resolved. Later census has 3688 more launches including 3608
six-vertex draws and 3640 RGB11F targets. Four small depth layouts still
fail. LOP.Z and LOP.NZ now implemented in interpreter and SPIR-V based
on public MaxAs grammar. 642 workspace tests passed with lavapipe.
Layer11 reached a packed depth target. LOP disappeared as a blocker.
Depth-only experimental triangles now accept no layer export for slice
zero, run the fragment program, coalesce depth writes in tiled order,
and preserve stencil via projected reads. Host tests cover scissor,
read-only rejection, rollback, both stencil orders, sub-GOB clears,
and six block heights. Keep the XY-only assumptions experimental.
Layer12 passed packed target planning and all 12 later depth plans.
Fragment execution blocked. XMAD.CSFU identified in the shader census.
Reference for signed addend corrections (no emulator core):
https://envytools.readthedocs.io/en/latest/hw/graph/maxwell/cuda/int.html
Implemented in reference and SPIR-V, differential checks passed. Layer13
started before coalescing program pins and GPU mapping binary search.
647 workspace tests with EMU_FRAG_RUN passed including those changes.

Layer13 reached texture instructions after CSFU. Layer14 incomplete.
Layer15 at 3.55B classified TEXS kind 3 and five TLDS kind 5 instructions
on a tiled Z24S8 mipmapped texture. Added integer fetch, normalized sampling,
explicit LOD, mip views and projection of earlier writes. The experimental
host path requires readable descriptors and rejects overlapping output.
Corrected shared TIC/TSC fields using NVIDIA clb197tex.h. Scalar opcode
families checked with envytools gm107 disassembler tables. Register pairing
and mip layout still require independent hardware confirmation.
652 workspace tests passed with lavapipe plus focused upload rollback and
feedback checks. Production still rejects missing stage/position state.

Layer16 rejected the texture dimension check. Layer17 isolated a sampler
border (7), packed Z24S8 with depth in G, and sampler reduction. Corrected
the depth swizzle, rejecting unsupported stencil reads. Added min/max for
nonzero-weight taps and narrow float texture reads. 653 workspace tests
passed with EMU_FRAG_RUN. Six prepared draws, zero committed game draws
in layer17. Layer18 tests these fixes in the sandbox.

Layer18 passed shader execution and then rejected the batch as Other,
six prepared. Added explicit feedback reporting and per-mip use tracking.
Only untouched mip levels may overlap output. Descriptor and sampled-level
pins remain protected. Tested overlapping unused and selected levels.
Procedural color now supports RGB11F and RGBA8/BGRA8, with component mask
validation, physical ordering and Z-pass accounting. 653 tests passed.
Layer19 running with these changes, no release.

Layer19 advanced from 6 to 14 prepared draws. Draw 15 refused TLDS.LL
outside the mip extent. No commit or frame. Added partial coverage and
top-left ownership, paired triangle launches, and a trial-only probe for
the first adjacent row/column of normalized depth textures. Layer20 is
a transient zero-only experiment. Layer21 replays those pixels with 0
and 1 and rejects divergent exports. Neither proves hardware behavior.
655 workspace tests including lavapipe pass. No Android changes.

Layer21 confirmed divergent depth exports. The default trial rejects any
such tap (unknown-edge-mode). Layer20 assumed zero for nine adjacent taps,
prepared 16 and rejected unmodelled engine state on color clear. Only
for locating downstream issues, append --experimental-edge-zero to the
sandbox command above. This compares both endpoints, counts divergent
exports and assumes zero. Never cite that probe as verified rendering.
Layer22 also includes per-launch image reuse and B197 serial cache controls.
657 tests passed with lavapipe and 6 dump-inbox tests passed.

Layer22 and 23 matched the depth sensitivity at three pixels (nine
individual fetches), then failed on color clear. Layer24 identified
B197 INCREMENT_SYNC_POINT via static state categorization. Added ordered
increments with reserved bit validation, ownership, count and commit
tests. 658 workspace tests plus one focused service test passed. Temporary
RUN_DS_NOW experiment was never exercised and removed. Layer25 runs
the explicit edge-zero probe with completion handling.

Layer25 passed syncpoint preparation, then failed on sampler addressing
at draw 17. Layer26 reached the output layout on the same draw after
adding mirror and border taps. Layer27 incomplete. IMPORTANT earlier
edge results used a wrong depth register. Two independent Mesa driver
paths (nouveau compiler nak/from_nir.rs copy_fs_outputs_nv and gallium
nouveau/nvc0/nvc0_program.c) agree on four registers per enabled target
and a reserved mask slot before depth. Corrected shared SPH decoder and
tested sparse outputs, depth R1 and depth R5 with disabled color targets.
661 workspace tests passed. Layer28 rechecks without --experimental-edge-zero.

Layer28 still rejects draw 15 with divergent depth outputs after the
register fix. Layer29 with --experimental-edge-zero prepared 17 draws,
then R8 without layer. Layer30 target rejected. Layer31 passed with
single-slice R8 and viewport/scissor intersection. Layer32 identified
shader branch target rejection at draw 18. Extended the scan to 64 KiB,
stopping on the shader terminator. Narrow integer conversions now have
reference and SPIR-V differential tests. Validate branch targets on
reachable paths only. Layer33 uses these changes. 663 tests passed.
No commits of graphics work in the game submission, zero resolved frames.

## 2026-12-20 • Android 0.28.49-dev (89) and Z-cull

User requests files.algosculptor.com for all further releases. After
verification use artifact-publish emulator on versioned APK and ZIP,
check both downloads, sidecars and ranges. This supersedes the old
mirror note. No GitHub visibility changes or public GitHub push.
(APK releases: superseded on 2026-12-29, see the top of this file.)
0.28.49-dev both mirrored and verified. APK SHA-256
f00445044678ec6b8e89c15d6e1f126d7a107d46bf09c46f39b70587b4c4b522.
Cached Gradle/Kotlin override as below. 636 workspace tests plus
separate Z-cull depth test, 46 Android unit tests. Upgraded 88 to 89
on read-only shared-api35, verified Drift frame and stopped AVD.
Pre-frame status tested via unit tests. No physical code 89 evidence.

Phone code 88, Realme RMX5061 API 37, 40.087 active seconds:
455M instructions, one GPU submission, zero queued or presented.
Matching sandbox checkpoint near 425M had 2002 methods with no
clears, draws or rejections. Code 89 separates these counts, guest
submit error replies and pending VI fence waits. The later experimental
color-clear rejection was all 11 B197 Z-cull region controls. Validate
their fields and keep the hierarchical cache empty because the software
path reads actual samples. Z-cull load/store remain explicit errors.

Same 3.55B experimental sandbox after change prepared seven color
clears and six experimental layered draws. Now rejected on depth-clear
with one unknown clip-family control. Whole batch rolled back, zero
committed draws, one VI buffer pending, zero resolved. Next classify
the clip family with static labels in state_families and check the
effect on clear bounds. Android still strictly rejects incomplete
vertex state. No claim of Pokémon rendering. Follow sandbox rules below.

## 2026-12-20 • Android 0.28.48-dev (88) playable homebrew checkpoint

The included Drift AArch64 NRO drives its own physics, collision, score,
GPU scissors, clears, triangle draws, NVMap and VI presentation. Search
Drift in the library and tap Play Drift. Hold ▲ or ▼ to move through
gaps. Host input uses a tick and two direction bits only for the exact
included binary. This is a prototype with 16×8 guest graphics and a
custom input mailbox. General HID and commercial gameplay remain open.

Verified 635 Rust workspace tests with EMU_FRAG_RUN, LLVM fixture check,
SmokeSandboxTest, Android unit tests, APK verification and matching
0.28.47-dev signing certificate. Used cached Gradle 8.11.1 with a temporary
Kotlin 2.1.0 override (/tmp/emu-plugins20.gradle) after pinned wrapper
download timeout. No project plugin changes. On shared-api35 x86_64
read-only AVD, installed 87 then upgraded to 88, verified visible guest
frames, held controls both ways, pause/resume, collision, restart and
score increment. Stopped owned AVD. No physical phone result.
Private /mnt/data/emulator-0.28.48-dev.apk and matching ZIP verified.
APK SHA256 c05f974e8f7532d71e2ceefe5fb2d2e445a434ecd952209fd8f89c31c158a12e.
GitHub reported PUBLIC visibility. Private release authorization only,
so no push, public mirror or auto-update release. Preserve AGENTS.md.

For the commercial target, use only CPU-gated tools/dump_inbox.py smoke
in the private non-root systemd sandbox. Host-only --display-summary
--experimental-layered --max-steps 3550000000 --timeout 540 tested a
bounded procedural R16F layered raster path, instance progression and
winding. Six draws prepared under explicit unverified Vertex B and
Z=0 W=1 assumptions. A later UnmodelledState/color-clear rejected the
whole batch (7 engine, 3 pipeline, 1 raster). Zero committed draws,
one pending VI buffer, zero resolved. Android and default execution
keep strict rejection. Next refine aggregate register classification
in CLI state_families using public class definitions, model and test
clear semantics and rollback, then retry. Keep stage/depth assumptions
out of normal rendering until verified. No raw guest output or secrets.

## Host checkpoint after 701539e

Goal remains first genuine game content. CPU-gated host work only.
Leave AGENTS.md edits alone. All private replays via dump_inbox.py smoke
inside its non-root systemd sandbox. No AVD, phone result, APK or timer.

The bounded shader path now validates fragment ImapPosition (NVIDIA SPH
table 9), decodes direct center IPA.PASS position reads, and uses a
separate FragCoord built-in in Vulkan. The CPU computes screen-linear
Z/W and 1/W from explicit guest positions and uses the same depth for
testing and fragment inputs. Reject normalized host projection if W is
observed. Verified varying W across a full synthetic surface in both
windings, mismatched SPH rollback, and mixed generic/coordinate input
with spirv-val and the host Vulkan harness. The layered probe also now
uses viewport Z scale and bias, including reverse depth.

SPH table 15 declares each output independently. No identified hardware
source so far defines the values of absent Z/W. Only the isolated trial
on XY-only exports evaluates Z=0 W=1. Its separately labelled result
cannot authorize stage selection, rendering, or producer fence completion.
The strict probe continues to report missing inputs.

Gated sandbox --display-summary --max-steps 4000000000 --timeout 540
reached budget, 97,484 IPCs, two UnsupportedDrawState rejections and
two pending frames. No memory fault or committed draw. Strict live W read
still blocked. Trial Z=0 W=1 produced a finite fragment at pixel center
(0.5,0.5). This replay included the new probe, before the bounded scalar
renderer additions. Final CPU-gated workspace tests passed 632 with
EMU_FRAG_RUN=/tmp/emu-frag-dec19. Next verify omitted position semantics
and VertexB selection on hardware or via authoritative compiler evidence.
A procedural layered R16F draw path is still required. Preserve rejection
evidence and never count a trial or an instruction budget as a frame.

## Host checkpoint after 918d219

Goal remains the first genuine frame. No AVD, phone validation, APK or timer.
Keep AGENTS.md user edits. Use only CPU-gated private non-root systemd
dump_inbox smoke for game testing, retaining aggregate counters only.

Before the dequeue change, the sandbox reached 3,586,549,738 instructions,
two rejected draws and two pending frames. One failed dequeue, then an
unmapped low-page null load. Last IPC did not identify the binder. This
is failure ordering, not proof of the guest's data flow.

Synchronous VI dequeue now parks the calling thread when the only available
allocated slots are held for presentation. A successful presentation signals
that generation. The thread retries SendSyncRequest with original registers
and unmodified TLS. Async returns WOULD_BLOCK. No synthetic signals, null
mapping or reuse of held buffers. Two-thread test runs a real nvdrv increment,
drains, resumes and retries. Also covers too-short replies, async exhaustion
and preservation of call arguments. CPU-gated workspace suite
passed 630 tests with EMU_FRAG_RUN=/tmp/emu-frag-dec19.

The deko3d Primer gl_ClipDistance note documents zero for unwritten clip
distances. Accept the low eight enable bits with the bounded decoder, which
still rejects any SPH clip export. General shader validation now checks
declared XY and Layer on all exits independently of complete XYZW for final
SPIR-V. Layer-selected draws remain explicitly unsupported in the planner.
The diagnostic probe cannot commit a draw or invent reciprocal W.

Second gated optimized replay (--display-summary --max-steps 3750000000
--timeout 540) reached the instruction budget without a memory fault.
40,258 IPCs, zero synchronous dequeue parks, two UnsupportedDrawState
rejections, two pending frames, zero committed draws or resolved frames.
No proof the synchronous wait caused the improvement. Async WOULD_BLOCK
retries were not counted separately. Replay preceded the final short-reply
preflight guard and diagnostic cleanup, covered by the final workspace tests.

Next count async WOULD_BLOCK separately and verify longer-run stability.
The vertex probe again passed the XY/layer triangle and no clip exports.
Missing vertex B control and a live fragment reciprocal W remain. Determine
stage selection and missing Z/W semantics from hardware evidence before
implementing layered tiled R16F procedural rasterization. No fallback W.
Do not advance failed producer timelines or interpret the budget as success.

## Historical host checkpoint after 587479d

Goal remains the first genuine game frame. Local host work, no device
validation. Leave AGENTS.md edits alone. CPU-gated workspace tests passed
(626 with EMU_FRAG_RUN), and the LLVM fixture generator --check passed.

Pending VI producer fences no longer kill the QueueBuffer IPC. A bounded
FIFO holds the original NVMap view and a weak reference to the producer's
committed timeline. All fences and plane bounds must validate before the
hold. The application layer excludes held slots from reuse. Session drains
after successful supervisor calls, outside the kernel commit. Invalid
metadata and unknown syncpoints fail explicitly. No synthetic completion.
CLI and Android queued counts include waiting buffers. CLI reports pending
and a fixed fault category without printing guest payloads.

The new original vi-fenced fixture (examples/homebrew/vi-fenced.nro)
queues before writing, then signals via IPC. Tests check exact pixels in
order through the Android FFI callback and step the session one instruction
at a time across the wait. The service tests cover failed preflight,
slot reuse, ordering, rejected increments and delayed callback failure.
This demonstrates the host path only. The bounded GPU planner accepts
SET_SPA_VERSION only for the architecture already advertised by nvdrv.

Final private, CPU-gated non-root systemd dump_inbox smoke with
--display-summary --max-steps 3700000000 --timeout 540 reached
3,586,559,313 instructions. The old QueueBuffer fault is gone. Two
UnmodelledState/draw rejections, two queued frames still pending their
fences, zero committed draws or resolved frames. The only retained
setting is user-clip. No shader-version rejection. The next fault was
cpu-unmapped-low-page. It follows the rejected draws. Causality unknown.
No AVD or physical Mali device was involved. No game frame or APK.

Next trace the failure path after rejected submissions using only aggregate
categories. Do not map the null page or advance a failed fence. Establish
how enabled user clip planes interact with absent SPH clip exports, how
the active vertex stage is selected and how XY-only exports supply W.
Actual procedural layered rasterization is still needed. Keep game tests
in the private sandbox. No timer or new phone report requested.

## Historical host checkpoint after db8acbb

Goal remains a genuine guest frame. Host-only checkpoint. Keep AGENTS.md
edits untouched. 621 workspace tests passed with the original host Vulkan
harness built from tools/spirv-run/frag_run.c and EMU_FRAG_RUN set. Optimized
emulator-cli built. Both builds and dump_inbox smoke started at >=80% idle.
No device or APK claim.

The bounded shader decoder now supports direct constant sources for MOV,
FADD and FMUL with the checked PT encodings. Each draw snapshots the
referenced words for vertex group 0 and fragment group 4, in upload order,
before scalar execution and SPIR-V emission. Invalid binds remain blocked
per stage and bank. Unbound, short or aliased reads fail explicitly. No
zero substitution for constant reads, dynamic LDC or barriers. Earlier
constant uploads are projected but other overlapping writes are rejected.
The last pending upload now flushes before alias checks. Synthetic tests
cover rollback, two distinct draws, register vs constant arithmetic,
binding lifetime, SPIR-V validation, and a late aliased shader overwrite.

The private non-root systemd replay with the binding changes reached
3,483,382,657 instructions. The five stage binding offsets no longer block
the draw. There were 17 bound banks and no invalid slots. This confirms
selector state only. The probe still needs reciprocal W. Six prepared
clears rolled back on UnmodelledState/draw. One queued VI buffer and
zero resolved frames. Final optimized replay reproduced the same failure
and binding counts at 3,483,401,719 instructions.

Next investigate SPA version and user clip enable, which remain the two
retained draw settings. Check vertex stage selection and how a shader
exporting XY and layer can supply reciprocal W. No implicit vertex enable,
default W, disabled clipping or fence completion without evidence. The
procedural layered draw still needs a real renderer path. Use only the
private non-root dump_inbox smoke --display-summary --max-steps 3600000000
--timeout 540 with CPU gate and aggregate-only output. No timer.

## Historical host checkpoint after b95b1c7

Goal remains a genuine guest frame. Local host work only. No APK, Android
validation or playable game claim. Keep the existing AGENTS.md changes.
617 workspace tests passed with EMU_FRAG_RUN=/tmp/emu-frag149, including
host Vulkan and Android FFI tests. Checked LLVM assembly and derived
fixtures. All 33 changed synthetic binaries differ by one byte each.
The old rollback tail selected a legal sampler mode. The generators now
set a reserved bit instead. Invalid selectors reject even after a draw.
A valid late selector persists for the next draw and blocks the legacy
texture path until real descriptor and constant bank resolution exists.

Conservative CFG liveness skips only proven dead direct pixel IPA reads.
The probe checks the live reciprocal-W chain and three vertices' varying
exports. It can interpolate at a trial pixel center from explicit finite
positive W and viewport XY, without inferring coverage. No W fallback,
no floating point cancellation. Swizzle is absent on this launch. New
single-sample, counter, stream, selector and viewport clip handling is
limited to the bounded pipeline. Both Z clip ranges contain its strictly
validated 0..W vertex volume. Unsupported reports and clipping still fail.

Final CPU-gated non-root systemd dump_inbox smoke --display-summary
--max-steps 3600000000 --timeout 540 stopped at 3,483,382,652 instructions
with UnmodelledState/draw. Six prepared clears rolled back. One queued
VI buffer, zero resolved, zero committed draws. Other retained draw
settings fell from 16 to 2 plus five constant binding offsets. The two
are SPA version and enabled user clip planes. The candidate vertex SPH
declares no clip distances (Table 17), exports XY and layer and supplies
all scaled varying lanes for this fragment. It still lacks explicit W.
The trial fragment stopped at the live reciprocal-W dependency.

Next establish supported SPA version and user clipping behavior for
absent clip exports. Trace vertex stage selection and initial position
semantics independently. Do not assume a stage is enabled from its offset
or manufacture W. Validate actual bound constant consumers before lifting
the binding rejection. The bounded stream path still cannot execute this
procedural layered draw. Keep sandbox results aggregate only. No timer.

## Historical host checkpoint after 620cfc8

Still targeting a genuine game frame. 611 workspace tests passed including
the host Vulkan fixture and Android FFI diagnostics. No Android device
validation or APK warranted. Source changes local. Leave AGENTS.md edits alone.

The first draw is a non-indexed three-vertex array launch. The diagnostic
now resolves array start and instance from command state. It reruns per
launch even on shader cache hits. The candidate vertex shader produced
three non-collinear finite XY pairs and a common in-range layer on the
only enabled tiled R16F volume target. The next diagnostic feeds that
layer, trial pixel center (0.5, 0.5), and stage-specific projected constants
to the fragment interpreter. It fails on reciprocal W. This is an input
dependency, not a proven cause of every failed draw. No coverage inferred.
Viewport XY clip present, both Z limits missing. Depth test and writes
enabled with explicit ZT_SELECT zero. The bounded renderer now handles
that detached case with bounds disabled and valid test/write controls.
The Android depth test now checks the detached case against expected color
and unchanged depth bytes and still rejects reserved target counts.

Packed FIRST and SUBSEQUENT array/index launches update instance state.
Do not infer indexed IDs from array starts. Explicit BEGIN remains FIRST
only. The current draw planner still excludes per-instance streams and
general shader inputs. Captured inactive controls are only inert under
the existing strict triangle planner. Other retained settings fell from
41 to 16 plus five binding offsets. See refused_draw_state families.
Final replay at 3,483,389,800 instructions stopped on UnmodelledState/draw.
Six prepared clears rolled back. One queued VI buffer, no resolved frame.

Next verify how Maxwell supplies the missing W. NVIDIA SPH Table 15
lists independent Position XYZW bits and gives no default. SET_ATTRIBUTE_DEFAULT
does not define Position. Check viewport swizzle, active pipeline selection,
and whether the fragment IPA result actually reaches a live output. Do not
invent Z/W, infer vertex enable from an offset, or signal a pending fence.
Resolve remaining draw controls and real bindings before publishing pixels.
Continue using gated, non-root dump_inbox sandbox and aggregate output only.

## Historical host checkpoint after aba2218

Goal remains genuine guest display on the Realme. 605 workspace tests
passed with the host Vulkan fixture. No APK or device claim. Replays
must use the gated, non-root dump_inbox sandbox.

The first rejected draw is a three-vertex triangle with XYZ frustum
clipping, depth enabled, six viewport transform components and only two
clip components. Eight CT routes select only one live target (slot zero,
tiled R16F volume). The planner now allows explicitly disabled extra
routes and validates inactive raster state for single-sample filled
triangles. Unknown formats and live additional targets still fail.
The replay reduced other retained settings from 72 to 41, plus five
bind-group method offsets. Those five offsets are not a count of banks.

The vertex candidate reads vertex/instance IDs. Without constants the
three-invocation diagnostic stopped at a constant read. Stage/slot
bindings now snapshot CB selectors. The diagnostic projects earlier
uploads over backing memory, rejects unbound or out-of-range reads,
and keeps the real draw blocked. With constants, trial IDs 0,1,2 at
instance 0 produced non-collinear finite XY and a common layer. This
is a shader experiment only. It does not establish the actual ID base,
layer bounds, Z/W, depth behavior or any rendered pixel.
Final guarded replay confirmed the same result at 3,483,382,820 steps.
UnmodelledState/draw rolled back six clears. One VI buffer queued,
zero resolved, producer fence pending.

Next validate SET_DA_OUTPUT vertex-ID start selection, global bases,
index vs array launches and per-instance progression. Bind the vertex
stage only with verified control semantics. Distinguish missing viewport
depth limits from X/Y clip state. Confirm omitted position Z/W semantics
before translating XY-only exports. Keep the draw transactional. Do not
treat shader census results as live bindings or signal a pending fence.

## Historical host checkpoint after 338a349

Goal remains genuine guest game output on the Realme. The first refused
fragment shader reads flat Layer. Its module now emits, raising the
fragment count to 17/27. A shader census is diagnostic only. It does
not bind shaders or signal the VI fence.

Direct flat fragment Layer and PrimitiveId preserve raw integer bits.
Vertex Layer uses SPV_EXT_shader_viewport_index_layer and requires header
declaration plus a store on every reachable exit. The host-only Vulkan
fixture draws two triangles to the third layer using translated Maxwell
vertex and fragment programs, checking primitive 1 and layer 2. Compile
tools/spirv-run/frag_run.c with -lvulkan, use EMU_FRAG_RUN and spirv-val.
Host test enables geometryShader, multiViewport and the layer extension.
No Android capability or device validation yet. A separate viewport-index
experiment passed spirv-val but returned float-one bits instead of index
zero with no explicit vertex viewport export. Kept that input rejected.

SET_RT_LAYER now tracks fixed volume slices independently of CLEAR_SURFACE
and honors reset to zero. Geometry-controlled layer selection and layered
depth are rejected at draw time. Existing narrow software draw path
cannot consume the general vertex shader layer export yet. See NVIDIA
clb197.h, Nouveau TargetNVC0::getSVAddress and Khronos
SPV_EXT_shader_viewport_index_layer for the interfaces.

603 workspace tests passed. Latest gated systemd sandbox replay faulted
at 3,483,382,491 instructions with UnmodelledState/draw, 5 binding and
72 other retained settings. Six prepared clears rolled back. One queued
VI buffer, zero resolved frames. The first draw sets shader-controlled
layer selection, no geometry or tessellation stage reported enabled.
The vertex candidate declares and actually writes Layer on the zero-input
path, alongside only XY Position. Next verify how the last active vertex
stage selects the volume slice and which raster state supplies the remaining
position semantics. Keep the missing-control, viewport, stream and
attribute checks. No forced Z/W, implicit binds or fabricated frames.
No APK warranted. Keep dump work in the gated non-root sandbox.

## Historical host checkpoint after 99742f6

Goal remains a genuine game frame on the Realme. 600 Rust workspace
tests passed with EMU_FRAG_RUN and spirv-val, including host Vulkan
differentials. No Android or game compatibility claim.

First refused draw has eight CT routes with slot zero first, a small
tiled R16 float volume. Extending the single-layer raster path to address
slice zero with block-depth stride moved this from unsupported-target to
tiled-target in the sandbox. All 1024 test pixel addresses match the
independent sector iterator. No layered rendering or MRT support implied.

The first vertex candidate declares two position lanes per the type 1
header, contains only X and Y position stores, and writes exactly those
lanes with diagnostic zero inputs. Do not add arbitrary Z/W values. Check
clipping and stage linkage. The replay did not report window-space
mode or depth-disabled. Vertex stage control is still missing. No real draw may use
the diagnostic zero-input environment.

The old TexOther group included five DEPBAR, five TXQ, one TLDS and one
unclassified instruction. Synchronous scoreboard waits raised fragment
zero-input exits and SPIR-V emissions from 8 to 13 of 27. The bounded 2D
TXQ dimension query (level-zero RZ input and XY subset) did not cover
those five queries. The next probe found register-selected mip levels.
Implemented register TXQ, F32 F2F rounding/modifiers, bounded LOP,
flat and single-sample centroid interpolation. The first fragment passed
F2F, then IPA. With flat and centroid support 14/27 fragment probes
exited and 13 emitted modules before the register TXQ change. A completed
zero-input invocation is not evidence of correct real texture bindings.
The scalar API rejects missing mips. Vulkan tests use valid levels only.
References: NVIDIA Shader Program Header tables 1 and 15, clb197.h, and
envytools envydis/gm107.c for instruction encodings.

Final sandbox replay after register TXQ reached 3,483,368,861 instructions,
17/27 fragment zero-input exits and 16/27 SPIR-V modules. First fragment
fails SPIR-V at a special input outside the supported generic and position
ranges. Next classify the semantic against the public Nouveau attribute
map, including layer, viewport and front face. Avoid assuming a specific
builtin. Two TLDS and one unsupported texture mode remain elsewhere.
Six clears prepared but rolled back at UnmodelledState/draw. Five binding
and 73 other draw settings still gate the submission. One VI buffer pending,
zero resolved or varied frames. Keep testing on host, no APK warranted.

## Historical host checkpoint after a365401

Goal remains a truthful game frame on Realme. No APK or actual game pixels
yet. Run the private dump only with the non-root systemd sandbox in
tools/dump_inbox.py. Use the CPU gate at >=80% idle, and only aggregate
display-summary output. Keep raw shaders, keys, dump and captures private.

The GPU census now distinguishes a header-validated slot 1 candidate with
offset and GPR count but no control from a genuinely enabled vertex stage.
No enable default assumed. Direct Maxwell ALD/AST move raw attribute lanes.
ISCADD is implemented in both the scalar executor and SPIR-V translator.
In sandbox runs 2/20 vertex candidates initially exited with zero inputs.
After ISCADD, 18/20 exited, one each still encountering I2I and XMAD.
Of 27 fragment programs, 8 exited and emitted modules. These probes cannot
establish correctness with real input or a completed draw.

Vertex SPIR-V now shares the fragment control-flow dispatcher, maps generic
inputs, Position and varyings, and checks definite writes to all four
Position components on every reachable exit. Explicitly reject unsupported
attributes and stage-specific instructions. The host differential harness
now supplies a triangle buffer to a translated guest vertex program paired
with translated fragment programs. Compile tools/spirv-run/frag_run.c
with -lvulkan and set EMU_FRAG_RUN to the executable for cargo tests.
VertexIndex/InstanceIndex translation assumes matching draw bases. Reference
for the attribute layout is Mesa Nouveau nv50_ir_target_nvc0.cpp,
TargetNVC0::getSVAddress. Translation is diagnostic, still outside the
restricted runtime draw path.

The bounded software rasterizer now supports single-layer R16_FLOAT color
writes in linear and tiled memory, using half conversion and 16-byte sector
boundaries. Tests cover scissors, padding and preparation isolation.
The live four-byte framebuffer contract remains restricted to RGBA/BGRA.

### Latest verification and next work

591 workspace tests passed with EMU_FRAG_RUN and spirv-val. The last
sandbox replay (after R16 and path analysis, before VertexIndex and
InstanceIndex support) faulted at 3,483,345,375 guest instructions.
Six clears prepared, one queued buffer, no committed draw or resolved
frame. First draw still reports unsupported-target, even after adding
R16. Distinguish target layer, volume and clip/layout rejections in
ColorRegisters::draw_target next. Inspect the actual selected routing
before assuming slot zero is active. 78 draw settings still gate execution.

First vertex candidate wrote only two Position lanes on zero inputs.
All 18 executable candidates failed the all-path Position check. Audit
direct AST offsets and SPH output masks and check for a stage linkage
requirement. Do not synthesize the other components. The first fragment
also failed translation. Twelve fragment probes reached TexOther, a
broad fallback that needs instruction-family classification before
implementing semantics. Keep first-draw diagnostics distinct from the
remaining command census. No further phone evidence needed yet.

## Historical host checkpoint after 3948b4e

584 Rust workspace tests passed. Host-only progress. The goal remains real
game content on the Realme display. No synthetic fallback or forced fences.

The first full replay after correcting PARMSEND (MME destination 6)
reached 3,483,382,689 instructions. Six color clears prepared before a
packed vertex-array draw. None committed. One VI buffer pending its fence,
zero resolved or varied frames. No APK warranted. Draw profile now reports
zero unclassified locations, 5 binding and 73 other retained settings.
Missing vertex control, viewport, attribute and stream state still block
the narrow draw planner. Both vertex and fragment paths currently require
the exact shaders in crates/shader/src/header.rs. Shader census translation
is separate. Never substitute a fixture shader or signal a rejected batch.

Remaining clear preflight after the refused draw found 48 color and 10 depth
plans, 4 depth layout/control failures and 3 mixed/stencil commands. The
64-launch limit is below the full batch size. The new tiled RGBA/BGRA
software draw test matches all reference pixels, with padding preserved.
Only inactive secondary streams, routes and blend equations can be retained
without affecting a validated single-target, stream-zero draw.

The 13 earlier blockers fell to one in a sandbox replay after checking
Tegra initialization versions, paired instrumentation, cache policy and
disabled CSAA. The remaining setup method was Falcon04. The bounded MME
mailbox now applies masked writes to private PGRAPH state and permits the
calling macro to read completion. A 200M-instruction sandbox run confirmed
that all 29 setup calls passed validation. Register storage alone does not
establish that raster or shader behavior is correct. Public driver protocol
references are devkitPro/deko3d source/maxwell/{pgraph.mme,engine_3d.def,
gpu_3d_base.cpp} and NVIDIA clb197. Do not import emulator source.

Depth probes showed omitted sparse, base and access settings on all 14
depth-only clears. Single-layer clears model dense writable layer zero
at reset, still rejecting explicit unsupported state and inaccessible
backing. The depth clip can be smaller than storage. R8_UINT now takes the
low byte per Vulkan clear conversion. Previous sandbox classified both
remaining color failures as out-of-range R8_UINT before this change.

## Historical host checkpoint after 5b2721e

577 workspace tests passed. The CPU-gated sandbox with the new timestamped
64-bit Z-pass report and separated render-layer state reached 3,483,382,820
instructions. One setup submission, zero committed draws or clears, one
UnmodelledState/color-clear rejection, one pending VI fence and zero images.
13 unresolved state locations remain at that operation across configuration
(7), firmware (1), instrumentation (2), pipeline (1) and version checks (2).
No phone input needed. Do not discard unknown state or signal partial work.

The rejected batch contains 71 clear commands and 3,695 BEGIN/END pairs.
A pair alone does not establish a draw. Three report releases, two 64-bit
Z-pass queries and another counter request occur in the rejected batch.
The current software path has a 64-launch and 4 MiB preparation budget,
a 64x64 draw limit and single-GOB depth for draws. Handle those limits deliberately
before expecting a whole batch to commit. Keep the guest submission atomic.
Run the sandbox command below with a 3.6B instruction budget. The new
refused_clear_plans summary replays color and depth registers on a private copy
and stops at rebind. It does not execute or commit any graphics work.

Color-only layout planning advanced from 6/54 to 49 after single-slice
base inference, then 51 after separating clip height from plane stride.
The next run found 12 packed depth/stencil targets and 2 nonzero depth
array pitches. New coverage includes tiled single-layer ZF32, depth-only
Z24S8 and S8Z24 with projected stencil preservation, and masked sRGB clears.
The packed formats follow NVIDIA clb197 and Mesa nv50 format mappings.
Do not infer the sRGB write mode for enabled intermediate channel values.
The Android ZF32-only fixture rejects stencil-only targets and the projection
still requires a ZF32 surface. No change to the Android release channel.

Last sandbox (before R8_UINT) reached 52 planned color clears, 2 R8_UINT,
10 missing depth state, 4 unsupported packed depth layouts and 3 mixed or
stencil operations. No depth plan succeeded. R8_UINT now supports raw red
values through 255 and rejects overflow. Next split the depth failures by
missing field and layout check before repeating the sandbox. Prioritize
identification of the 13 state locations blocking every launch. A plan does
not establish that the guest range is mapped, in budget, or drawable.

## First-frame investigation after ac62dfa

Real dump, CPU-gated systemd sandbox only. At 3.483B instructions the first
clear targets an R16F tiled volume. It now passes isolated layout planning
and interval generation. A rejected submit still cannot signal the producer.
Earlier run with MRT and before Z-pass support reached 3,483,382,657
instructions, one setup submit, one rejected color-clear batch, one VI queue,
zero resolved or varied images and VI pending producer fence. No Android
build or phone retest warranted yet.

Changes cover scissored tiled surfaces, volume slices, color attachment
selection, half and packed floats, RG16 SNORM and R8 UNORM. Extra draw state
is retained separately and still blocks unsupported draws. Host tests cover
explicit and packed triangle commands, report releases and passing-fragment
counts. The rollback fixture now uses an unknown register because sampler
binding is recognized. The CLI emits aggregate state families and counts
nonuniform RGB as candidates only. Never print private entries, shader data
or pixels. Only application content on the real display meets the goal.

## Post-build 87 host work (historical)

Latest sandbox result with the GPU and VI changes, before the final
operation labels and zero-threshold channel-open publication, faulted at
3,483,369,756 instructions. One setup submit, 2,002 methods, zero clears,
zero draws, one UnmodelledState rejection, one queued buffer, zero resolved.
The final error is now VI pending producer fence. Surface validation and
transform checks passed to that point. Never bypass this wait or signal a
rejected batch. No evidence yet that the rejected batch is the only cause.
559 Rust workspace tests passed on the final code. No Android release.
Next run the sandbox with --display-summary --max-steps 3600000000
--timeout 540. Check the new operation label and classify remaining unknown
state by documented functionality. Verify the color target layout and
clear planner independently. Preserve fail-closed behavior for unknown
actions. No additional phone report needed to reproduce this.

Goal is the first genuine guest frame. Keep using the sandbox below.
The grouped surface fault was the allocator's SIZE_VALIDATED flag on a
generic tiled image. The new resolver accepts that annotation and still
checks all bounds. It supports cropped flips and quarter turns. The item
transform is independent of sticky producer bookkeeping. NVMap lookup
now supplies the owning driver's committed syncpoint timeline. Unknown
and pending producer fences fail closed. No asynchronous wait is modeled.

The rejected GPU operation was a color clear. A diagnostic probe also
found that its target failed the old planner independently of the unknown
state guard. Macro scratch writes now remain in the macro register file.
Secondary clips and scissors are separate from slot zero. Surface clears
support viewport clipping and complete unpadded block-linear UNORM8
targets. Partial tiled clears and tiled draws remain unsupported.
The synthetic GPU-to-VI test verifies exact BGRA pixels and fence gating.
The CLI summary now labels rejected operations without printing guest
values. Preserve atomic rejection of any remaining unknown state.

Public interface references for this work
- [Maxwell B](https://raw.githubusercontent.com/NVIDIA/open-gpu-doc/master/classes/3d/clb197.h)
- [Surface flags](https://developer.nvidia.com/docs/drive/drive-os/7.2.5/public/drive-os-linux-sdk-api-ref-ea/group__NvRmSurfaceFlags.html)
- [Producer queue](https://android.googlesource.com/platform/frameworks/native/+/f3f9cff35355e146c2c52aef10e9f8b8ae166065/libs/gui/BufferQueueProducer.cpp)
- [Queue input](https://raw.githubusercontent.com/switchbrew/libnx/master/nx/include/switch/display/buffer_producer.h)

## Build 87 display investigation (historical baseline)

Use `python3 tools/dump_inbox.py smoke --display-summary --max-steps 6300000000 --timeout 1000`
after checking CPU idle. This sandboxed diagnostic selects the same VI
resolver as Android and counts headless resolutions separately from draws.
No actual presentation or Android driver is involved. It omits filenames
inside the archive, guest logs, registers, addresses and shader data.
The first submission by the end of the 174,960,640-instruction slice
committed 2,002 methods with zero copies, clears or draws. The first
700M-instruction smoke reproduced the phone's service plateau and passed
it. Two longer sandboxed runs both faulted at 3,483,389,832 instructions.
One committed submission, zero committed draws or clears, one rejected
submission (UnmodelledState), one VI queue attempt, zero resolved images.
The second run identified the terminal error as VI unsupported surface flags.
This is a grouped guard in crates/services/src/scanout.rs, covering scan mode,
second field offset, flags and auxiliary fields. The specific field is unknown.
Separate the guards into static error categories and verify each supported
field against original fixtures before changing acceptance. The independent
GPU issue is the strict draw/clear guard in crates/gpu/src/methods.rs.
Identify which state is required and implement its semantics. Never skip
the guard or count a resolved buffer as a successful game render.
Build 87 phone evidence ended earlier. No physical Vulkan result inferred.
193 CLI, service and GPU tests plus six dump inbox tests passed.
Keep all captures and private inputs outside version control.

## 0.28.47-dev (87)

Android program sessions present supported single-plane VI buffers from
committed NVMap allocations. The original vi-scanout fixture checks padded
rows, offsets and presentation across surface replacement. ProgramActivity
attaches after startup and tracks active time, last IPC service, committed
guest GPU submissions, VI queue attempts and successful frame callbacks.
Quiet intervals are informational. No title compatibility claim.

Verified 545 Rust tests, 45 Android unit tests and Android 15 virtual device
instrumentation including offscreen submission accounting, reset, detached
skips and exact surface pixels. Continue with producer fences, allocation
lifetime and a guest GPU draw reaching the display queue. See
docs/emulator-readiness.md. Keep private reports and captures out of Git.
The repository is public. Automatic diagnostic uploads require a private
destination. Release updates use the emulator.apk asset independently.

## Working Agreement & Invariants

- **Original Clean-Room Core**: Emulator written completely from scratch. Do not fork, link, copy, import, or vendor code from `upstream/` or third-party emulator cores. `upstream/` is purely historical reference and excluded from builds.
- **Target Hardware**: Realme GT 7 Dream Edition (`RMX5061` / `MT6989` / `Mali-G720-Immortalis MC12`). Eventual target game: Pokémon Legends: Z-A. Commercial games do not boot yet.
- **Execution Model**: Autonomous progress. Once a milestone or checkpoint is verified, proceed directly to the next planned task without repeatedly asking for user go-aheads.
- **Batch Verification**: Batch connected features, positive tests, rejections, rollbacks, and lifecycle coverage into single APK builds.
- **System Constraints**:
  - Maintain strict 16 KiB page-alignment across `arm64-v8a` and `x86_64` native libraries in APK builds.
  - Export all 22 required native engine symbols.
  - Respect CPU-gating (run heavy operations only when CPU idle $\ge 80\%$).
- **Notifications**:
  - `agent-releases`: Sent ONLY after successful build verification and publishing, containing permanent release-page and download links.
  - `agent-tasks`: Sent at the conclusion of tasks summarizing actions taken.

---

## Private Dump Inbox (host-side game testing)

- **Purpose**: lets the user drop their own game dump (`.nsp`/`.xci`) plus `prod.keys`/`title.keys` on this VPS so commercial-title boot work can iterate on host with `emulator-cli run-nsp` instead of one phone/report cycle per fix.
- **Upload**: `https://dumps.algosculptor.com` (needs a proxied Cloudflare DNS record `dumps` -> this VPS; Caddy basic auth, user `dump`, password in `/root/.config/emulator-dumps/credentials`). Uploads are 8 MiB chunks with per-chunk SHA-256 and resume, because Cloudflare caps request bodies at 100 MB. Browsers pause minimised/background tabs, so the page retries forever and resumes when visible again; for multi-GB dumps prefer the terminal uploader `tools/dump_upload.py` (stdlib only, also served at `/dump_upload.py`): `python3 dump_upload.py Game.nsp`. Dropping files into `/srv/emulator-dumps/games|keys` over `scp` works too.
- **Pieces**: `tools/dump_inbox.py` (`serve` / `status` / `smoke`), `tools/systemd/emulator-dump-inbox.service` (user `emudump`, loopback `127.0.0.1:8791`, sandboxed), `/etc/caddy/sites/emulator-dumps.caddy`, installer `tools/install_dump_inbox.sh` (idempotent; re-run after editing `dump_inbox.py` or `dump_upload.py`), tests `tools/test_dump_inbox.py` (`cd tools && python3 -m unittest test_dump_inbox`).
- **Storage**: `/srv/emulator-dumps/{incoming,games,keys}`, mode 0700, never in Git. Content is validated on finish (PFS0 / XCI `HEAD` magic, `name = hex` key lines); rejected uploads are deleted. Whole-file SHA-256 is computed in the background, CPU-gated at >= 80% idle.
- **Agent use**: `python3 tools/dump_inbox.py status`, then `python3 tools/dump_inbox.py smoke [GAME] [--max-steps N] [--memory-max 11G] [--timeout 1800]`. `run-nsp` reads the whole NSP into RAM, so keep an eye on memory for multi-GB titles.
- **Sandboxed smoke (user requirement)**: `smoke` builds `emulator-cli` outside the sandbox, then runs it in a transient `systemd-run` service as the dump owner (`emudump`, not root): no network namespace or socket syscalls, read-only filesystem, `/root` and the inbox hidden, zero capabilities, seccomp `@system-service`, `LimitCORE=0`, cgroup memory cap and wall-clock limit. Only the binary, the chosen game and the key files are bound read-only under `/run/emulator-smoke/`. It refuses to run unsandboxed (needs root + systemd). Never run `emulator-cli` directly against the dump as root; go through `smoke`.
- **Run report**: `run-nsp` accepts up to 1e12 steps and prints a `--- run report ---` block (rate, SVC/IPC counters, registers, disassembly around PC, sampled hot PCs) on budget exhaustion, exit or fault. Key and game contents must never be printed, logged, committed or sent off this host.

---

## Active Status & Latest Releases

- **Current Git HEAD**: `HEAD` on `main` (tracked at origin `sahuishan01/emulator`).
- **Latest Release**: `v0.28.45-dev` (versionCode 85) ships everything below (first APK since v0.28.43; v0.28.44 was never published). Awaiting device report. (1) Kernel condvar/mutex queues now drop waiters whose wait already ended (timeout/cancel); before, a signal could hand a mutex to a timed-out thread, which caused the 2.77e9 guest-wide deadlock (owner tag `0x14e`). (2) `audout:u` rewritten on the buffer path: List 0/2 and Open 1/3 with A/B or auto name buffers, 48 kHz stereo `DeviceOut` only (other rates, names and 6 channels are rejected with a result code). (3) `IAudioOut` is now an explicit **null sink**: append/release/contains/count/played-samples/flush/volume plus a real release event. Samples are discarded and buffers are released as soon as the out is started. (4) `svcGetInfo` 20 (UserExceptionContextAddress) returns the first 0x200 bytes of the main TLS page instead of 0 (the guest wrote to `0x1c0`). (5) The `run-nsp` report now names the last IPC service and command. Tests: `crates/services/tests/audout.rs`, plus new kernel sync and GetInfo tests. (6) **Own firmware, no Nintendo dependency (user direction 2026-11-17)**: the project ships its own replacement system data under `crates/services/sysdata/` and never needs a firmware dump. First piece: `pl:u` serves the bundled DejaVu Sans (free license) for all 7 font types: load state LOADED, one obfuscated copy (8-byte header `magic^key`, `size^key` big-endian, data XORed with the key) at region offset 0, data offset 8, `GetSharedFontInOrderOfPriority` fills the type/offset/size buffers. CJK and console symbol glyphs are absent. Firmware-NCA upload support in the dump inbox is now unneeded for fonts; do not build a firmware-extraction path. **Z-A host result with the bundled font**: font polling is gone (GetLoadState 16 calls). (7) **Horizon-style memory accounting (fixes the 3.18e9 abort)**: the kernel now charges image + main stack + heap + svcMapPhysicalMemory pages (`used_non_system_memory`), not every mapped byte. GetInfo 21 = pool - system resource size, 22 = that charge, 7 = 22 + sysres, 17 = modelled page-table use (4 KiB per 2 MiB physically mapped). svcMapPhysicalMemory and svcSetHeapSize fail with **LimitReached (0x10801)** past 21. Pages mapped by services, svcMapMemory aliases and TLS are not charged; they still count against the host budget (pool + 256 MiB headroom). Why: Z-A's SDK free-memory query is 21 - 22 plus committed-free pages, and the game claims all of it as its main heap. Its `malloc` slow path (`0x105070 -> 0x17588e8 -> 0x1757904`) then asks the SDK region allocator for 4 MiB chunks. With the limit enforced, the first chunk gets LimitReached, the SDK unmaps the uncommitted heap (`svcUnmapPhysicalMemory 0xc39dc000`) and then commits on demand. Before, our headroom let those maps succeed until the host budget ran out (old result 0xcc01). (8) **Kernel result codes corrected** to Horizon numbering: OutOfMemory 0xd001 (was 0xcc01), InvalidAddress 0xcc01 (was 0xe601, used for misaligned addresses), new InvalidPointer 0xe601 (unreadable user buffers: WaitSynchronization handle list, QueryMemory output), LimitReached 0x10801; failed mutex/condvar word reads and SetMemoryPermission on unmapped ranges return InvalidCurrentMemory. (9) `run-nsp` report lists the last 512 memory SVCs with mapped bytes, and `--trace` hits now include a frame-pointer backtrace. Tests: `crates/kernel/tests/memory_accounting.rs`. (10) `run-nsp --symbol HEXADDR` names an import slot or the nearest export, `--imports HEXADDR:SUBSTRING` lists a module's import slots and PLT stubs (both forwarded by `smoke`). (11) **pl:u region holds plain sfnt** after the 8-byte obfuscated header (the console exposes decoded TTF; Z-A's `nn::fontll` rejected XORed data, which caused the 3.45e9 null deref below: no font matched glyph 0x3f). Original `ITimeZoneService` (`crates/services/src/timezone.rs`): own fixed-offset zone table and rule format, LoadLocationNameList/LoadTimeZoneRule, real calendar math for ToCalendarTime(WithMyRule)/ToPosixTime(WithMyRule); unknown zones and foreign rules fail with time results. (12) `acc:u0` follows the real command table: one local user ("Player"), ListAllUsers/ListOpenUsers, GetProfile (cmd 5, unknown uids rejected), InitializeApplicationInfo V0/V1/V2 (100/140/160), TrySelectUserWithoutInteraction, IsUserAccountSwitchLocked; profile images and network service accounts fail explicitly. Tests: `crates/services/tests/{timezone,account}.rs` with a shared CMIF rig in `tests/common`. (13) **Applet (2026-11-18)**: `IApplicationFunctions` follows the real table. Cmd 1 is **PopLaunchParameter -> IStorage** (it used to be an invented "InitializeApplicationCopyrightFlag" that returned success with no object, which caused Z-A's null deref at `0x6262a70`). One process-wide `AppletState` (owned by `ServiceManager`) holds the message queue (FocusStateChanged at launch, NoMessages 0x680 once drained, event signaled only while non-empty) and the launch channels (PreselectedUser 0x88 bytes {magic 0xc79497ca, selected 1, uid} for the default user, given to every title because the NACP is not parsed; empty user channel; NoDataInChannel 0x480). `IStorage`/`IStorageAccessor` have bounded reads and writes (InvalidOffset 0x3ee80). IDisplayController, ILibraryAppletCreator and IDebugFunctions now fail explicitly. (14) `aoc:u` 50 CheckAddOnContentMountStatus; `acc` 101 GetBaasAccountManagerForApplication (manager commands fail explicitly: no network service account). (15) **Save data** (`crates/services/src/savedata.rs`): fsp-srv 51/53 mount real journaled account/device saves (user space). The writable mount works on a copy that Commit publishes; unmounting without a commit discards it; read-only mounts see the committed tree. IFileSystem uses the real command table with X-buffer paths; IFile/IDirectory are implemented; open files lock their paths; capacity is 256 MiB per save. **Not persisted across runs yet.** Tests: `crates/services/tests/savedata.rs`. (16) `bcat:u`: empty offline delivery cache (enumerate returns 0; IBcatService exists but its sync commands fail explicitly). (17) `csrng` from the host CSPRNG (`/dev/urandom`, explicit failure if unreadable). `hid` 1004 SetTouchScreenResolution is stored (`HidService::touch_resolution`). (18) **HID shared memory now uses Horizon's layout** (it was made up: a fake "counter = 17" sat where each npad entry keeps its u32 style set, so every npad read as FullKey|JoyRight, and `nn::hid::GetVibrationDeviceHandles` aborted at 3.79e9, svcBreak after SetTerminateResult 0x2a2). One handheld controller (npad 0x20, entry 8, style Handheld, attributes 0x3f); other npads and devices are disconnected; every LIFO holds one static sample. **Host input is not wired in yet.** (19) nvdrv: MAP_BUFFER_EX remap (flag 0x100, handle 0) re-kinds a sub-range of an existing mapping (65 failures in Z-A before); GET_GPU_TIME reads the guest virtual clock (`ServiceContext::virtual_time_ns`). The run report now lists failed nvdrv opens and ioctls with the first failure's argument words (`emulator_services::nv_failures`). Remaining failures: ctrl-gpu `0xc0084713` (8-byte args, called once with zeros) and the `/dev/nvhost-tsg-gpu` open. (20) **NVN queue initialisation fixed (2026-11-18)**: the 4.50e9 null command buffer came from `nvnQueueInitialize` (`0x6538e60`) failing silently. `NvRmGpuChannelCreate` returned NotSupported because our GET_CHARACTERISTICS used the later Linux nvgpu layout. NvRm read "flags bit 8" from the high byte of our inline-to-memory class (0xa140) and chose a TSG channel backend whose bind is a stub returning 2. The struct now follows the Switch layout (gpc_mask/SM arch 0x503/warp count/VA bits/reserved before flags at 0x50, classes from 0x58, flags 0x55). Also added: `/dev/nvhost-tsg-gpu` (bind/unbind/enable/disable/preempt/interleave/timeslice), VSMS_MAPPING over Ioctl3, ALLOC_GPFIFO_EX2 up to 64K entries with flags 1, SET_ERROR_NOTIFIER, SET/GET_USER_DATA, SET_TIMEOUT, ZCULL_BIND. Debug method: trace NvRm return values (`--trace` after each `bl`), resolve PLT stubs with `--imports 607f000:Nv`, watch the decision bytes with `--watch`. Note: our disassembler prints `adds wzr, wN, #1` (cmn) as `cmp wN, #1`. (21) **Original Opus decoder (2026-11-18)**: new crate `crates/opus` (`emulator-opus`), written for the project from RFC 6716/8251: range decoder, SILK fixed-point synthesis + resampler, CELT (PVQ, energy, FFT IMDCT, PLC), hybrid and multistream. No libopus at runtime or build time; `tools/opus_fixture.py` uses the host libopus only to generate the regression fixture `crates/opus/tests/data/libopus_fixture.bin`. Conformance: all 12 RFC 8251 vectors give exact final ranges and >100 dB SNR (`OPUS_TESTVECTORS=/tmp/opusref/vec/opus_newvectors cargo test -p emulator-opus --release --test rfc_vectors -- --nocapture`; the vectors are not in Git and /tmp may be wiped). `IHardwareOpusDecoder` decodes single-stream 0/4/6/8 and multi-stream 2/5/7/9 packets framed as 8-byte big-endian {size, final range} (range mismatch or malformed packet -> 0x226f, input <= 8 bytes -> 0x106f, size beyond input or output too small -> 0x66f). Manager 2/6 open and 3/7/9 size multi-stream decoders from the X-buffer OpusMultiStreamParameters. Mixing single/multi commands and SetContext (1/3) fail explicitly. PCM is real decoded audio; it still goes to the `audout` null sink. (22) GPFIFO SUBMIT over **Ioctl2** takes its entries from the inline input (count must match the inline size; reply is the 24-byte argument only). The run report now lists why the GPU model rejected submits (`emulator_services::nv_submit_errors`). (23) **Loan conflicts are range-specific (fixes the 5.22e9 fault)**: Z-A carves Opus work buffers back to back from one heap block; the second `svcCreateTransferMemory` (`0x205398d000+0xa000`, right after `0x2053983000+0xa000`) faulted because `lend()` compared backing-wide owner counts, so the first loan's own pin blocked every later loan in the same mapping. Backings now track live slice ranges (`shared.rs`). Unlendable TM pages (unmapped, uncommitted, non-RW, already lent/pinned) return InvalidCurrentMemory 0xd401 to the guest instead of faulting. **Z-A host run 2026-11-18 (before 23)**: 5.22e9 steps, 877 s, 5.9 MIPS; 204 Opus decodes, ~415k AudioOut IPCs (null sink); remaining nvdrv failures: 32x SUBMIT_GPFIFO Ioctl2 flags 0x104 -> NOT_SUPPORTED (args `0 0 2 0x104 0 0`: 2 entries, fence 0/0) and channel ioctl `0xc004481d` (arg 0x3fc00). (24) SUBMIT_GPFIFO flags: bit 2 (hardware entry format), bit 4 (suppress WFI) and bit 8 with fence value 0 accepted; non-zero increment-by-value, sync-fence (bit 3) and unknown bits stay NOT_SUPPORTED. (25) `ICommonStateGetter` 66 SetCpuBoostMode / 67 CancelCpuBoostMode (mode recorded in `AppletState`, no clock model). (26) GP entries: SYNC=wait accepted (in-order synchronous execution), zero-length NOP control entries skipped (`gpu::GpEntry`); privileged, subroutine, conditional and other control entries fail explicitly. The report's GPU rejection list now shows entry count, total words, control-bit census and first entries. **Z-A host run 2026-11-18 (after 23/24)**: 5.57e9 steps, 974 s; 38 Opus decoders opened, 8091 decodes; stopped on ICommonStateGetter 66 (fixed by 25). All 66 NVN submits were rejected by the GPU model: 65x `InvalidEntries` (empty, misaligned or >256 entries; cause unknown, see the new diagnostics) and 1x `Decode(UnsupportedEntry)` (addressed by 26). (27) **Kernel timers** (`crates/kernel/src/timers.rs`): one-shot/periodic timed signals on event `Rc<Cell<bool>>` (held weakly), fired by guest virtual time in the scheduler; when every thread is blocked, time advances timer by timer (bounded) or jumps to the earliest thread deadline. Services use `ServiceContext::timers()` from effects (`complete()` is the fallible step). (28) **60 Hz vsync**: `GetDisplayVsyncEvent` returns the display's single event, driven by a periodic 16.67 ms timer. (29) **Paced audio out**: `IAudioOut` buffers play back to back at 48 kHz of guest time and are released (event via one-shot timers) when playback would end; Stop pauses, Flush returns unplayed. (30) A64: SQSHL/UQSHL, SRSHL/URSHL, SQRSHL/UQRSHL (vector + scalar), SQDMULH/SQRDMULH. **Z-A host run 2026-11-18 (after 24-26, before 27-30)**: 5.99e9 steps, 1093 s; 16k Opus decodes; stopped on SQSHL `0x4ea44ca5` at `0x30bc5cc` (fixed by 30). GPU rejections: 52x `UnsupportedEntry` (2 entries, 2377 words, **subroutine bit set on both**, one SYNC) and 64x `InvalidEntries` (**557 entries / 15623 words**, all subroutine-level: over our 256-entry queue cap). **Next**: re-run the smoke after 27-30; GPU: support subroutine-level GP entries (bit 9 of entry1; check semantics: NVN uses them for command-memory chunks) and lift the 256-entry / 16K-word per-submit caps toward the channel's 64K entries; then the GPFIFO milestone: flags bit 2 (hardware entry format, same 2-word layout), bit 4 (suppress WFI), bit 8 (believed "increment by value": the pushbuffer raises the channel syncpoint fence.value times; unverified) need host-method support in `crates/gpu` (SYNCPOINTA/B 0x70/0x74, semaphores 0x10-0x1c, WFI 0x78, NOP) before NVN pushbuffers can execute; check the new submit-error list for the first unsupported 3D methods. Also open: GPFIFO submits via Ioctl2 (`0xc018481b`, inline entries) fail 12 times with flags 0x104 (bit 2 new hardware entry format, bit 8 Switch fence-increment variant); our submit accepts only flags <= 3. This is the GPFIFO milestone (Next Planned Steps 2). Channel ioctl `0xc004481d` (argument 0x3fc00) is unidentified and fails explicitly. (31) **GPU front end, 2026-11-19** (smoke runs 1-6, each ~6.5e9 steps / 1520 s wall limit, 4.3 MIPS, no guest fault): subroutine GP entries and 557-entry submits now decode. Rejected submits report a method census (binds per subchannel, first writes, top (subchannel, offset) pairs; `CENSUS_SEPARATOR` in `crates/gpu/src/submission.rs`). Z-A's first NVN submit (2 entries, 2377 words) binds s0=3D 0xb197, s1=compute 0xb1c0, s2=I2M 0xa140, s3=2D 0x902d, s4=copy 0xb0b5 on its one 3D channel; `class_allowed` now permits all graphics classes plus copy on a graphics context (copy-only contexts stay copy-only). That first submit must succeed or every later one fails with UnboundSubchannel. Host methods (<0x100) run on any subchannel: NOP 0x08, FB_FLUSH 0x24, MEM_OP_A 0x28, MEM_OP_B 0x2c ops 0x0e/0x10 (L2), WFI 0x78 are exact no-ops; semaphores 0x10-0x1c, syncpoints 0x70/0x74, interrupts and other MEM_OPs fail explicitly. I2M/2D bind but their methods fail. **Original MME expander** (`crates/gpu/src/macros.rs`): uploads 0x114-0x124 consumed, calls 0x3800+8n expanded into plain writes before execution, 3D register file for READ; encoding written from the public MME description (ALU ops 0-3/8-12, ADDI, bitfield insert / extract-shift imm/reg, READ, BRANCH with delay slot or annul; exit + delay slot; taken branch ignores exit). The extract-shift operand order is from memory and only confirmed by Z-A running further. Run 5 stopped at macro pc 315 (branch with exit, fixed). Runs 6-8: macros all execute. **Unmodelled 3D state policy**: LOAD_CONSTANT_BUFFER (0x2380-0x23cc) writes memory (ordered prepared runs, `constant_bytes` stat); other 3D writes the draw/clear models ignore are recorded and any batch that draws or clears while such state exists fails with `UnmodelledState(first offset)`; `THREED_ACTIONS` (I2M launch/data 0x1b0/0x1b4, report semaphore D 0x1b0c, report reset 0x1530, VERTEX_BEGIN/END 0x1614/0x1618) fail explicitly; compute stays strict. 2D/I2M accept configuration ranges only (`configuration_only`: 2D 0x200-0x57c, 0x800-0x834, 0x860-0x8f8; I2M 0x180-0x1ac); their triggers fail. Ranges are from memory of the public class layout, confirmed only by Z-A progress. Runs 9-18 (2026-11-19), each fix driven by the run report: **original I2M executor** (`crates/gpu/src/i2m.rs`, shared by the 3D class and 0xa140): pitch destinations, single-line launches need no PITCH_OUT, launch bits SYSMEMBAR_DISABLE (6) and semaphore size (12) accepted; block-linear, semaphore completion, reductions, incomplete data fail. **Compute** records setup state; LAUNCH 0x2bc and 0x1b0c fail (0x2bc as compute LAUNCH is from memory). **MME shadow RAM**: track / passthrough / replay; mode 1 (track-with-filter, used by the first NVN submit) modelled as track (filter unknown). 3D 0x1530 (report reset) is plain state. **Host semaphores** (0x10-0x1c): 4-byte release, acquire eq/geq/and (unsatisfied acquire fails: synchronous model cannot wait), **16-byte release** writes payload, 0, 64-bit guest GPU time (`ChannelProcessor::prepare_at`, time from `ServiceContext::virtual_time_ns`, 16-byte aligned). **Syncpoints**: SYNCPOINTB increments collected (`PreparedSubmission::syncpoint_increments`), waits fail; the channel applies own-syncpoint increments, foreign ids NOT_SUPPORTED; SUBMIT_GPFIFO bit 8 (increment-by-value, Z-A uses value 4) requires pushbuffer increments == fence value (mismatch is recorded in the submit-error list). Host SET_REFERENCE 0x50 kept. **nvmap fix**: alloc flags 0-3 are cache attributes, not permissions (flags 0 made objects read-only -> GPU writes PermissionDenied); GPU access now follows the guest page permissions at import. **Run 18 state**: first NVN submit succeeds; 747 x 558-entry submits stopped at SET_REFERENCE (fixed after run 18; run 19 in `/tmp/za-smoke19.log`); 62 x 21-entry submits stop at 3D 0x1618 (VERTEX_BEGIN/END: the first real draw). **Run 19 (after SET_REFERENCE)**: every NVN submit now reaches the draw boundary: 213 x 558-entry submits fail with `UnmodelledState(0x3468)` (a clear/draw while unmodelled 3D state is set) and 566 x 21-entry submits at VERTEX_BEGIN/END 0x1618; no host/fence/upload failures remain (the increment-by-value count has not been checked against a successful submit yet, because they fail before committing). **Next**: the real milestone is the 3D draw path: draws are refused by design (`UnmodelledState`, `THREED_ACTIONS` 0x1614/0x1618) until shaders (Maxwell SASS -> host), vertex/index fetch, render targets and the Vulkan backend exist; record the 3D state Z-A sets per draw from the census to scope it. **Run 20 (2026-11-19, 6.13e9 steps / 1340 s, no fault)**: `UnmodelledState` now lists every ignored 3D offset. Z-A's 558-entry submits (181 refused) set **331 distinct unmodelled 3D registers** before their first clear/draw (`/tmp/za-smoke20.log`, line 869). Groups (from the public class layout, unverified): 0x110-0x374 misc/sync config; 0x74c-0x7a8 and 0x910 rasterizer/sample state; 0xc10-0xcf4 (16 x {+0,+4}) viewport transform pairs plus 0xd00-0xd3c (8 x 2 words) viewport clip/scissor-like; 0xd64-0xdd8 polygon/depth misc; **0xe10-0xef8 (16 x 3 words) vertex stream/attribute-like**; 0xf54-0xfdc scissor/stencil; 0x1000-0x1794 blend, depth bias, vertex attribute formats, RT control, zeta, sample mask; 0x1910-0x1a2c culling/index/primitive; **0x1e04-0x1ef8 (12 x 6 words) blend per target**; **0x1f08-0x1f7c 30 words (vertex stream limits)**; 0x2310-0x2608 shader program/ctrl (0x2410+0x20n = 5 shader stage slots); **0x3400-0x34f4 macro-shadowed / MME scratch range**. Next: implement in the order (a) shader program bind 0x2000-0x2600 + Maxwell SASS decoder start (crates/shader), (b) vertex streams/attributes 0xe00/0x1f00/0x1660, (c) render targets/viewports, then Vulkan. Use cargo's exit status. **Run 21 (shader census, `run-nsp` 'shader programs at refused draws')**: only **one** program was captured: Fragment at GPU 0x61b0230 (SPH word0 0x00065462, 15360 bytes, 1440 words, 63 refused draws). Mix: FMNMX 368, FFMA 272, FSETP 140, FADD 136, TEXS 80, MOV 66, MOV32I 43, TEX* 40, FMUL 36, SYNC 36, PSETP 28, MUFU 20, XMAD 8, BRA 7, SSY 4, IPA 4, EXIT 5; unknown top16 0x0000 x120 (check: padding or a 32-bit-immediate form), 0x4bae x8 (likely FSETP cbuf variant mask), 0x5881 x4. **Open**: no vertex program was recorded - either VertexB (slot 1, 0x2040) is set only in the refused 558-entry batches (state never committed) or its control word differs; check before writing the translator. Next: decode/translate this fragment program's instruction set (float ALU, predicates, SSY/SYNC/BRA control flow, TEXS) in `crates/shader`. Process note: check cargo's exit status (`cargo test -q --workspace > log; echo $?`), not grep of its output - a build break was committed once that way. **Run 22 (2026-11-19, structured decoder `crates/shader/src/maxwell.rs`)**: typed fields for control flow, MOV/MOV32I, FADD/FMUL/FFMA/FMNMX/FSETP/PSETP/MUFU, IPA, XMAD, TEXS (field positions from memory, unverified). On Z-A's fragment program: 1299 of 1440 words decode, 105 all-zero words, 35 undecoded (FMUL32I x4, first at code+0x170 `0x1e23e29fbe770a0b`; IADD x4; top16 0x4bae x8, 0x5881 x4; 15 non-zero words with top16 0x0000). Log `/tmp/za-smoke22.log` line 891. Next: add FMUL32I/IADD/0x4bae/0x5881 forms, find what the zero-top words are (likely 32-bit-immediate forms), then translate decoded instructions (predicated SSA + SSY/SYNC/BRA structurization) to the IR. **Runs 23-25 (2026-11-19, after the v0.28.45 device run passed 4e9 instructions with no error)**: decoder adds FMUL32I, IADD (0x5c10 family), FCMP (0x4ba0 family; `0x4bae` = FCMP.GE cbuf) and FSET (0x58/0x48/0x30 families; `0x5881` = FSET.LT.FTZ, integer-mask result). The 15 'zero-top' undecoded words are **not instructions**: the scan runs past the program into neighbouring data (SPH word `0x65462` at code+0xdb0, GPU-address-like words `0x204d85c520`). The real program ends near code+0xbe8 with `BRA -0x10` (a halt loop through the bundle start; branch targets at a bundle start execute slot 1). New `crates/shader/src/cfg.rs`: basic blocks, SYNC targets from the SSY stack, explicit errors for stack mismatch / CC-tested flow / bad targets / reached undecodable words. **Run 25: Z-A's fragment program = 10 reachable blocks, CFG clean** (`/tmp/za-smoke25.log` line 903). New `crates/shader/src/exec.rs`: host reference executor (one invocation, f32 semantics, `Environment` for cbufs and IPA attributes); XMAD, TEXS/TEX, IADD.X/SAT, 64-bit MUFU and other IPA modes fail explicitly. **Next**: (a) XMAD semantics and TEXS/TEX field meaning (kind/mask → texture type and component layout), so the executor runs Z-A's whole program; (b) fragment output mapping from the SPH (which registers are colour outputs); (c) translate the CFG + instructions to SPIR-V (structured: SSY/SYNC regions → selection merges) and check it against `exec` on the same inputs; (c) VertexB capture (still never recorded at refused draws). Field positions remain from memory; the executor plus real render output is how they get confirmed. **Runs 26-27 (2026-11-19)**: XMAD now has typed fields (sign/high per operand, PSL, MRG, X, CC, mode Full/CLO/CHI/CSFU/CBCC; reg form 3-bit mode at 50, high_b 35, psl 36, mrg 37, x 38; cbuf form high_b 52, x 54, psl 55, mrg 56; imm form 16-bit) and reference semantics (CSFU, X and CC fail explicitly; the 3-instruction IMUL idiom is tested). Z-A's only XMAD form: high_a, sign_b, CHI. TEXS kind 2 (2D LZ, coords a/b) samples through `Environment::texture_2d` with a component table (d1=RZ: 0 R,1 G,2 B,3 A,4 RG,5 RA,6 GA,7 BA; else 0 RGB,1 RGA,2 RBA,3 GBA,4 RGBA → d0,d0+1,d1,d1+1; from memory). Z-A uses masks 0/1/4, handle 8. New `sph.rs`: general SPH reader; fragment outputs packed from R0 per enabled OMAP component, then sample mask, then depth (rule from memory). Z-A: Pixel v3 sass3, MRT, omap 0xf → rt0.xyzw = R0..R3. IPA decode widened to `0xe0xx` but only for Rc=RZ with bits 47..50 = 0b0111 (Z-A form: `0xe003...` PASS a[0x7c] = position W, `0xe043...` MUL a[0x80]). The census now runs `exec` on every program with zero inputs and prints XMAD/TEX/IPA forms with raw words (`/tmp/za-smoke27.log` line 905). **Run 28**: confirmed, exec now stops at the TEX at +0xc8 (`Unsupported { at: 200 }`, no fault, `/tmp/za-smoke28.log`). **Run 29 (2026-11-20)**: non-bindless TEX decoded (`Instr::Tex`: type 28/3, mask 31/4, handle 36/13, ndv 35, nodep 49, dc 50, aoffi 54, blod 55/3; from memory). The executor runs 2D + LZ with optional AOFFI (signed 4-bit x/y nibbles from `b`), writing the enabled mask components to consecutive registers from `d`; `Environment::texture_2d` now takes an `[i32; 2]` texel offset. DC, NDV, other types and LOD modes fail explicitly. Z-A's census now reports `exec (zero inputs): exits` (`/tmp/za-smoke29.log` line 910, 7e9 steps, no fault). **Next**: SPIR-V translation of the CFG checked against `exec` on the same inputs; then VertexB capture. Old note: the TEX at +0xc8 (`0xc0f8008120770407`: d R7, a R4, b R7, handle 8, bits 28-29 = 2 (type and/or array ambiguous), component mask bits 31-34 = 0b0010 (G), bit 54 = 1 (AOFFI?), bits 55-57 = 1 (LZ?)); verify those field meanings before modelling; then SPIR-V translation checked against `exec`. **Run 30 (2026-11-20): Maxwell fragment -> SPIR-V** (`crates/shader/src/translate.rs`, `translate_fragment(listing, cfg, sph)`). Dispatcher loop (`loop { switch(pc) }`) keeps any CFG structured; each block mirrors `exec::step` (same rejections). Registers are u32 Function variables, predicates bool. Host contract: cbuf bank n = set 0 binding n (`uvec4[4096]` std140 block); texture handle h = combined 2D sampler set 1 binding h; IPA a[0x70..0x7c] = FragCoord; generic a[0x80+16n+4c] = smooth vec4 Location n, IPA PASS = input * FragCoord.w (hardware interpolates attr/w), MUL multiplies that by the register, so `IPA.MUL attr, rcp(a[0x7c])` is exactly the smooth input; SPH flat/noperspective modes not read yet; colour target t = vec4 Location t (disabled components 0); depth = FragDepth; sample-mask output fails. Dynamic AOFFI is applied as coord + offset/textureSize(0) (Vulkan forbids non-constant Offset outside gathers). **Device-checked**: `tools/spirv-run/frag_run.c` renders one pixel on any Vulkan device; `cc -O1 -o /tmp/frag_run tools/spirv-run/frag_run.c -lvulkan && EMU_FRAG_RUN=/tmp/frag_run cargo test -p emulator-shader --test translate` compares rt0 bits with `exec` on lavapipe (ALU/branch/predicate/IPA/cbuf/XMAD and TEXS/TEX.AOFFI programs match bit-exactly). Without EMU_FRAG_RUN only spirv-val runs. The census translates every pixel program and prints `spirv: N words, spirv-val: ok|FAILED`. **Census fix**: a refused 3D batch now replays its remaining pipeline/region writes in record-only mode (`methods.rs::census_rest`) so programs bound after the first refused clear (suspected VertexB) get captured. **Next**: confirm VertexB in the next smoke, decode its instructions (ALD/AST/vertex IPA-free forms), write `translate_vertex`, then the draw path: vertex streams/attributes, viewport, render targets into the Vulkan backend. **Runs 31-33 (2026-11-20)**: the census replay captures **37 distinct fragment programs** (was 1). The SPIR-V block-type duplicate was fixed (multi-bank programs; the big 1440-word program is now 13380 words, spirv-val ok). New forms in decode+exec+SPIR-V, all lavapipe-differential-tested: TEX.LB (implicit LOD + bias; `Environment::texture_2d_bias`), I2F/F2I (32-bit only, F2I rounding 39..40, saturating, NaN->0), IADD32I, FADD32I, SHL/SHR (wrap bit 39, >=32 saturates), LOP32I, SEL, RRO (identity with modifiers; assumes MUFU takes plain radians, unverified). **Run 33: 10/37 programs exec + translate (spirv-val ok on all 10)**. Remaining blockers: TexOther forms (12 programs; first at code+0x10), LOP3 x6, F2F x3, BFE x2, LOP, I2F non-32-bit, XMAD form, TEXS kind != 2. **Key finding: VertexB is never bound through 0x2040**: `pipeline slots` shows s0 control 0x0, s1 never written, s2-s4 disabled (0x20/0x30/0x40), s5 = 0x51 + offset (pixel) at ~674k census points; 0x2040-0x207c never appears even among unmodelled offsets. **Next**: trace every write in 0x2000-0x217c (and macro calls whose expansion would hit them) per submit, including the first committed NVN submit and MME shadow mode-1 filtering (a filtered write equal to the shadow value would be dropped before `draw.write`); find where the vertex program is set. Then decode TexOther/LOP3/F2F/BFE, `translate_vertex`, vertex fetch, viewport, render targets, Vulkan backend wiring. No APK this session: nothing user-visible changed on device. **Previous Z-A host stop (3.45e9, fixed by 11)**: main thread null deref `ldr w8, [x0, #56]` at `0x25da5f0`: game `0x25dd320` inserts an entry keyed (0x3f, ...) and the immediate lookup `0x25de3ec` -> `0x25dd500` returns null (backtrace 0x2611718 <- 0x26111dc <- 0x1afd7b0 <- 0x12424fc). Hot PCs are in NVN (0x6537c4x/0x65383xx). Next: find why the insert or lookup fails. Then keep replacing firmware content (settings, system archives) with original data.
- **v0.28.44-dev** (unpublished) (versionCode 84): device run of v0.28.43 confirmed the 2.67e9 `hwopus` stop. New original `hwopus` manager: GetWorkBufferSize 1/5/8 (validated rate 8/12/16/24/48 kHz, 1-2 channels, own page-aligned budget), Open 0/4 adopt one copied transfer memory (kept alive by the decoder); `IHardwareOpusDecoder` decode and multi-stream commands fail explicitly (no Opus decoder yet). **Current Z-A host stop (2.77e9)**: every guest thread is blocked with no deadline. Threads 0 and 38 sit in ArbitrateLock on mutex `0x204440cdac` whose owner tag is handle `0x14e`, which is not a live thread handle. Most others wait on condvars (svc 0x1c) or WaitForAddress (0x34). Next: find who should own or signal these (an exited thread holding a lock, or a missing event or vsync source).
- **v0.28.43-dev** (versionCode 83): Z-A gets past the `0x26102b0` null deref (device-confirmed at 1.12e9 inst on v0.28.42) to 2.67e9 inst on host. Root cause was not the GLSLC version check: NVN `ProgramSetShaders` (`0x6537050`) counts stages with a non-zero GPU data address, and the shader pool's GPU address stayed 0 because (a) nvhost-as MAP_BUFFER rejected a 64 KiB big-page fixed map of a 0xd000-byte nvmap object (now rounded up, tail unbacked VA) and (b) AS mappings and nvmap objects per fd were capped at 64 (now 1024, matching the GPU core). Also: SQXTUN (vector/scalar), `IAudioDevice` (audren:u cmds 2/4; volume, channel count, events, device-name 0/3/6/10/13 with one `AudioBuiltInSpeakerOutput`), `run-nsp --trace HEXPC` / `smoke --trace` (registers on every hit, cap 4096). **Current Z-A stop (2.67e9)**: `hwopus` service not implemented (UnsupportedService). Still explicit/open: nvhost-as MAP_BUFFER flag 0x101 (remap, handle 0) -> NOT_SUPPORTED.
- **v0.28.42-dev** (versionCode 82): auto-copies a compact error excerpt (last 120 log lines, <=48 KiB) to the clipboard when a session faults; log dialog gains "Copy error tail".
- **v0.28.40-dev** (versionCode 80): multi-core scheduler fix (threads pinned to cores 1/2 and lower-priority any-core threads were starved by one busy thread; the Z-A job system never started), svcSleepThread -1/-2 yields, FRECPE/FRSQRTE, ProgramActivity session-start guard after shutdown. Awaiting device verification.
- **v0.28.39-dev** (versionCode 79): device run 2026-11-17 confirmed boot on RMX5061 (~9 MIPS, 63 IPCs in 4.5 s, no fault). Ships the 2026-11-16/17 Z-A host-smoke work listed under Next Planned Steps item 0 (PRFM decode fix, real exclusive monitor, WaitForAddress/SignalToAddress, NPDM/physical-memory SVCs, A64 crypto ext, lazy RomFS storage, VI/binder parcel codec, nvdrv Ioctl2/3 + AS/nvmap fixes). Awaiting device verification.
- **Previous Release**: `v0.28.38-dev` (versionCode 78).
  - **Horizon OS `svcQueryMemory` (SVC 0x06) Address Space End & Traversal Bug Fix**:
    - Analyzed device telemetry from realme RMX5061 running Pokémon Legends: Z-A (`c494c0f9225370e6e39d4c6634b0be1cbc74af087bb87ef9b271594ce84f2521.nsp`), which halted in an abort spin-loop at `pc=0x100740` (`b 0x100740`) with `x0=0xe601` (`RESULT_INVALID_ADDRESS`), `lr=0x100448`, `sp=0x8000ff60`, `x1=0x8000ff74`, and `svcs=22(last=0x6@0x101ba0)`.
    - Identified that the runtime link-editor (`rtld`) scans virtual memory sequentially using `svcQueryMemory` across all mapped regions and gaps to discover loaded NSO modules and their `MOD0` headers.
    - Discovered that when `rtld` queried past the end of mapped memory (reaching `1 << 39`, the boundary of the 39-bit address space), `crates/kernel/src/lib.rs` explicitly rejected `query_addr >= (1_u64 << 39)` with `RESULT_INVALID_ADDRESS (0xe601)`.
    - In the Horizon OS kernel (`KPageTableBase::QueryInfo`), querying beyond the end of the address space (`address >= address_space_end`) does not fail; it returns `RESULT_SUCCESS (0)` with a synthetic Inaccessible descriptor (`base_address = max_address`, `size = 0 - max_address`, `state = 0`, `permission = 0`).
    - Fixed `crates/memory/src/lib.rs`: `query_memory` now cleanly handles `address >= max_address` by returning the synthetic Inaccessible block (`base_address: max_address`, `size: 0u64.wrapping_sub(max_address)` = `0xFFFF_FF80_0000_0000`), allowing `rtld`'s traversal loop to wrap around to 0 and terminate cleanly without panic.
    - Removed premature `query_addr >= (1_u64 << 39)` rejection from `crates/kernel/src/lib.rs`.
    - Added unit test in `crates/kernel/tests/svc.rs` verifying sequential traversal over the entire address space past `1 << 39` with wrap-around termination.
    - Added integration test `guest_exefs_rtld_traversal_loop_survives_to_end_of_address_space` in `crates/session/tests/homebrew.rs` executing the exact guest A64 `rtld` traversal loop with real `svc 0x06` calls and clean exit.
  - **Invariants & Verification**:
    - Maintained strict 16 KiB page-alignment across `arm64-v8a` and `x86_64` native libraries in APK builds.
    - Exported and verified all 22 required engine symbols.
    - 100% pass rate across entire Rust workspace test suite and Android unit/verification tests.
- **Previous Release**: `v0.28.37-dev` (versionCode 77).
  - **A64 Live Instruction Disassembly & Register Observability**:
    - Implemented clean-room A64 disassembler in `crates/a64/src/lib.rs` (`pub fn disassemble(pc: u64, word: u32) -> String`) decoding any 32-bit ARM64 opcode into human-readable assembly mnemonics (`nop`, `ret`, `svc`, `b`, `bl`, `blr`, `br`, `b.cond`, `cbz`, `cbnz`, `tbz`, `tbnz`, `movz`, `movk`, `ldr`, `str`, `ldp`, `stp`, `adds`, `subs`, `cmp`, `csel`, etc.).
    - Added unit test `test_disassemble_common_instructions` in `crates/a64/tests/execution.rs` covering typical branch, arithmetic, load/store, conditional select, and supervisor calls.
    - Threaded live opcode, disassembly mnemonic, `sp`, `lr` (x30), and arguments `x0..x3` through `crates/android-ffi/src/program.rs` in `emulator_program_step_v1` JSON reports (`opcode`, `disasm`, `sp`, `lr`, `r0`, `r1`, `r2`, `r3`).
  - **Telemetry HUD & Automated Spin-Loop Diagnostics**:
    - Extended `ProgramActivity.kt` execution telemetry: periodic logging now records live opcode disassembly, link register (`lr`), stack pointer (`sp`), and register arguments (`x0`, `x1`).
    - Added automated spin-loop detection: if guest execution remains at the identical PC across 500,000+ instructions, the emulator logs a prominent warning identifying the exact repeated instruction, PC, and registers (`SPIN-LOOP DETECTED: pc=0x... executing '$disasm' repeatedly ($instructions instructions, x0=..., x1=..., lr=...)`).
    - Updated `GameViewportView.onDraw`: HUD overlay now displays the live disassembly mnemonic next to the Program Counter (`PC: 0x... [disasm]`).
  - **Clarified Historical Crash Reporting in Diagnostics**:
    - In `AppLog.kt`, annotated crash logs with the file's modification timestamp and an explicit note clarifying that historical crashes from prior sessions do not reflect current running sessions.
  - **Horizon OS VI BufferQueue State Machine Extensions**:
    - Extended `HosBinderDriver` in `crates/services/src/vi.rs`:
      - Code 4: `TRANSACT_DETACH_BUFFER` (transitions slot to `BufferState::Free`, returns status OK).
      - Code 5: `TRANSACT_ATTACH_BUFFER` (transitions slot to `BufferState::Dequeued`, returns status OK and allocated slot index).
      - Code 14: `TRANSACT_SET_PRE_ALLOCATED_BUFFER` (configures pre-allocated width, height, stride, format for the target slot).
      - Code 16: `TRANSACT_GET_BUFFER_HISTORY` (returns status OK).
    - Added integration test `vi_service_and_hos_binder_buffer_queue_lifecycle` in `crates/services/tests/contracts.rs` verifying Connect -> Query -> SetBufferCount -> Dequeue -> Request -> Queue -> Detach -> Attach -> SetPreAllocated -> Disconnect (100% passed).
  - **Invariants & Verification**:
    - Maintained strict 16 KiB page-alignment across `arm64-v8a` and `x86_64` native libraries in APK builds.
    - Exported and verified all 22 required engine symbols.
    - 100% pass rate across entire Rust workspace test suite and Android unit/verification tests.
- **Previous Release**: `v0.28.36-dev` (versionCode 76).
  - **Live Kernel SVC & IPC Telemetry Observability**:
    - Instrumented `Kernel` (`crates/kernel/src/lib.rs`) with live metric tracking: `svc_count`, `last_svc_id`, `last_svc_pc`, `ipc_count`, and `last_ipc_cmd`.
    - Exposed telemetry accessors in `Kernel` and threaded metrics through `crates/android-ffi/src/program.rs` in `emulator_program_step_v1` JSON reports (`svcCount`, `lastSvc`, `lastSvcPc`, `ipcCount`, `lastIpcCmd`).
    - Extended `ProgramActivity.kt` execution telemetry: periodic logging now records live supervisor calls and IPC commands (`svcs=$svcCount(last=0x$lastSvc@0x$lastSvcPc), ipcs=$ipcCount(lastCmd=$lastIpcCmd)`), enabling instant diagnosis of whether guest runtime linker (`rtld`) is actively querying system state or stalled in user-space logic.
  - **Guest Diagnostic Break & Output Logging**:
    - Updated `SVC_BREAK` (0x26/0x2C) in `crates/kernel/src/lib.rs` to record the guest Program Counter (PC) where the break occurred (`guest svcBreak: reason=..., info1=..., info2=... at pc=0x...`).
    - Added dedicated logging in `ProgramActivity.kt` (`AppLog.i("ProgramActivity", "Guest diagnostic output: $guestOutput")`) so any guest assertion breaks, debug strings, or panic outputs appear immediately in diagnostic logs and logcat.
  - **MIPS Rate Tracking & Telemetry Fix**:
    - Fixed MIPS calculation in `ProgramActivity.kt`: preserved `currentMips` across sample iterations rather than losing the calculated rate when sample intervals are under 400ms, ensuring real-time MIPS is accurately displayed on HUD and reported in logs.
  - **Invariants & Verification**:
    - Maintained strict 16 KiB page-alignment across `arm64-v8a` and `x86_64` native libraries in APK builds.
    - Exported and verified all 22 required engine symbols.
    - 100% pass rate across entire Rust workspace test suite and Android unit/verification tests.
- **Previous Release**: `v0.28.35-dev` (versionCode 75).
  - **Horizon OS Kernel Supervisor Call (SVC) ABI Corrections**:
    - `SVC_QUERY_MEMORY` (0x06): Fixed page-specific information output pointer handling. When callers provide an `out_page_info` pointer in `cpu.x[1]`, the kernel now writes `0_u32` through the pointer to guest memory (`memory.write_u32(in_pageinfo_addr, 0)`) in addition to returning `cpu.x[1] = 0` and `cpu.x[0] = 0`, eliminating uninitialized stack reads during runtime link-editor (`rtld`) memory scans.
    - `SVC_GET_INFO` (0x29): Corrected register return ABI to return queried values in `cpu.x[1]` alongside returning `cpu.x[0] = 0` (and dual-writing to `out_ptr` in `cpu.x[0]` when aligned). Prevents userspace wrappers from clobbering queried results with the input `info_type`.
    - Implemented full coverage for extended InfoTypes: `SystemResourceSizeTotal` (16), `SystemResourceSizeUsed` (17), `ProgramId` (18), `InitialProcessIdRange` (19), `UserExceptionContextAddress` (20), `TotalNonSystemMemorySize` (21), `UsedNonSystemMemorySize` (22), `IsApplication` (23 returning 1), `FreeThreadCount` (24 returning 128), `ThreadTickCount` (25), and `IsSvcPermitted` (26 returning 1).
    - `SVC_GET_PROCESS_ID` (0x24) & `SVC_GET_THREAD_ID` (0x25): Aligned register return ABI to deliver IDs in `cpu.x[1]` with `cpu.x[0] = 0` (with dual-write to `out_ptr` when valid).
    - `SVC_SET_HEAP_SIZE` (0x01): Aligned to deliver heap base in `cpu.x[1]` and support optional pointer write in `cpu.x[0]`.
  - **Address Space & ASLR Boundary Synchronization**:
    - Synchronized `InfoType_AslrRegionAddress` (12) and `InfoType_AslrRegionSize` (13) with `LOAD_BASE` (`0x10_0000`) and the active process layout, resolving address-range mismatches where `rtld`'s module discovery scan previously skipped loaded NSOs outside the reported ASLR space.
    - Connected `InfoType_HeapRegionAddress` (4) to dynamically report `kernel.heap_base`.
    - Added `kernel.set_aslr_region()` and connected NPDM `title_id` to `InfoType_ProgramId` in `Session::from_exefs_with_services`.
  - **Invariants & Verification**:
    - Maintained strict 16 KiB page-alignment across `arm64-v8a` and `x86_64` native libraries in APK builds.
    - Exported and verified all 22 required engine symbols.
    - 100% pass rate across entire Rust workspace test suite and Android unit/verification tests.
- **Previous Release**: `v0.28.34-dev` (versionCode 74).
  - **NVIDIA Tegra X1 Maxwell Architecture Discovery & Characteristics**:
    - Completed full 160-byte `GET_CHARACTERISTICS` ioctl (`0x80044705`) on `/dev/nvhost-ctrl-gpu`: reports GM20B architecture (`arch: 0x120`, `impl: 0x0B`, `rev: 0xA1`), `threed_class` (`0xB197` MAXWELL_B), `compute_class` (`0xB1C0` MAXWELL_COMPUTE_B), `gpfifo_class` (`0xB06F`), `inline_to_memory_class` (`0xA140`), `dma_copy_class` (`0xB0B5` MAXWELL_DMA_COPY_A), big pages (64 KiB), and multi-processor counts. Resolves NVN runtime initialization failure when querying 3D and compute engine classes.
    - Implemented `GET_TPC_MASKS` (`0x800c4706` / `0x80044706`) returning active TPC bitmask `0x3` (both TPCs active on Tegra X1).
    - Implemented `SYNCPT_INCR` (`0xc0040015` / `0x80040015`) on `/dev/nvhost-ctrl` for direct guest syncpoint increments.
  - **Maxwell Compute Class & Flexible GPFIFO Submissions**:
    - Added `MAXWELL_COMPUTE_B` (`0xB1C0`) constant in `crates/gpu`, supporting compute engine context allocations (`ALLOC_CONTEXT`) and subchannel engine bindings (`EngineState`).
    - Relaxed GPFIFO submission flags in `nvchannel.rs`: supports flags `0` (none), `1` (wait only), `2` (get only), and `3` (wait + get), with conditional syncpoint advancement strictly when `fence_get` (bit 1) is active.
  - **Horizon Applet Proxy & System Settings Extensions**:
    - Aligned `IApplicationProxy::GetSelfController` (command 1) to always deliver `ISelfController` in `moved_objects`, while preserving `user_id = 1u64` in `data` for legacy compatibility.
    - Extended `set:sys` with `GetColorSetId` (3) returning `BasicBlack` (0) and `GetNotificationVolume` (13) returning `1.0f32`.
  - **Invariants & Verification**:
    - Maintained strict 16 KiB page-alignment across `arm64-v8a` and `x86_64` native libraries in APK builds.
    - Exported and verified all 22 required engine symbols.
    - 100% pass rate across entire Rust workspace test suite and Android unit/verification tests.
- **Previous Release**: `v0.28.33-dev` (versionCode 73).
  - **Horizon OS Applet Manager (`appletOE` / `appletAE`) Controller Architecture**:
    - Implemented full clean-room `IApplicationProxy` sub-interface hierarchy (`CommonStateGetter`, `SelfController`, `WindowController`, `AudioController`, `DisplayController`, `LibraryAppletCreator`, `ApplicationFunctions`, `DebugFunctions`), resolving startup crashes when official Nintendo SDK CRT calls `OpenApplicationProxy` (command 200) and attempts to query child controllers.
    - `ICommonStateGetter`: Implemented `GetEventHandle` (0) returning kernel readable event handle, `ReceiveMessage` (1) returning focus change message `0x0F`, `GetOperationMode` (5) returning Handheld (0), `GetPerformanceMode` (6) returning Handheld (0), and `GetCurrentFocusState` (9) returning InFocus (1).
    - `ISelfController`: Implemented `Exit` (0), `LockExit` (1), `UnlockExit` (2), `GetLibraryAppletLaunchableEvent` (9) returning kernel event handle, `CreateManagedDisplayLayer` (40) returning layer ID 1, `CreateManagedDisplaySeparableLayer` (41), screen shot and operation mode change notification handlers.
    - `IWindowController`: Implemented `GetAppletResourceUserId` (1) returning user ID 1 and `AcquireForegroundRights` (10).
    - `IAudioController`: Implemented `SetExpectedMasterVolume` (0) and `GetMainAppletExpectedMasterVolume` (1) returning 1.0f32.
    - `IApplicationFunctions`: Implemented `InitializeApplicationCopyrightFlag` (1), `EnsureSaveData` (20), `GetDesiredLanguage` (21) returning "en-US", `SetTerminateResult` (22), `GetDisplayVersion` (23) returning "1.0.0", `NotifyRunning` (40), `GetPseudoDeviceId` (50) returning 16-byte pseudo UUID, and gameplay recording stubs (66, 67).
  - **Horizon OS Event Handle IPC Abstraction**:
    - Created `EventHandle` (`crates/services/src/event.rs`) bridging kernel `Object::ReadableEvent` to guest IPC responses, enabling services (`applet`, `nvdrv`, `time`) to pass real waitable event handles back to guest threads via `ServiceReply.moved_objects`.
  - **Horizon OS System Settings (`set:sys` / `set`) Extended Primitives**:
    - Implemented `GetSystemLanguage` (2) returning AmericanEnglish (1), `GetPrimaryAlbumStorage` (5) returning SdCard (1), `GetProductModel` (8) returning Erista (1), `GetDeviceNickName` (11) returning "Switch", and `GetFirmwareVersion` (14) returning 0x100-byte Horizon OS 18.1.0 struct.
  - **Horizon OS Steady Clock & Time Services (`time:s` / `time:u` / `time:a`)**:
    - Implemented `SystemClockService` (`GetStandardUserSystemClock` 3, `GetStandardNetworkSystemClock` 4), `SteadyClockService` (`GetStandardSteadyClock` 5), `TimeZoneService` (`GetTimeZoneService` 6), and `GetSharedMemoryNativeHandle` (20).
  - **Horizon OS NVIDIA Driver (`nvdrv` / `nvdrv:a` / `nvdrv:s` / `nvdrv:t`) Extended Commands**:
    - Implemented `QueryEvent` (4) returning syncpoint event handles for guest synchronization, `SetClientPID` (8), `DumpGraphicsMemoryInfo` (11), and multi-buffer ioctl routing (`Ioctl3` 13).
  - **Filesystem Proxy (`fsp-srv` / `fsp-pr`) & Service Port Aliasing**:
    - Implemented `OpenDataStorageByProgramId` (202), `OpenDataStorageByDataId` (203), `OpenRomStorage` (204), and `SetGlobalAccessLogMode` (1005).
    - Registered official service port aliases `time:a`, `nvdrv:t`, `fsp-pr`, and `apm:sys`.
- **Previous Release**: `v0.28.32-dev` (versionCode 72).
  - **Dynamic Surface Lifecycle & Worker Thread Handover**:
    - Replaced asynchronous executor-task queueing in `ProgramActivity.kt` (`onSurfaceTextureAvailable`, `onSurfaceTextureSizeChanged`, `onSurfaceTextureDestroyed`) with lock-free atomic handover (`pendingSurface` / `surfaceNeedsUpdate`).
    - Resolved critical issue where `NativePrograms.setSurface` was starved from executing because `worker` was occupied by the continuous execution loop: surface changes are now dynamically applied by the worker thread itself at the top of each execution step.
    - Updated `onSurfaceTextureDestroyed` to return `true`, allowing Android to synchronously and safely reclaim the `SurfaceTexture` without asynchronous release tasks or uncaught `RejectedExecutionException` during Activity destruction.
  - **Live Boot Telemetry & Instruction Counter HUD**:
    - Updated `GameViewportView.onDraw`: dynamically displays the live instruction count and MIPS rate beneath `BOOTING GUEST RUNTIME…` during the initial guest boot phase before frames are presented, making execution progress immediately visible to the user.
    - Added periodic `AppLog.i` status logging every 2.5 seconds during execution (logging state, instructions, PC, MIPS, and presented frames) so diagnostic captures reflect live CPU activity.
  - **Diagnostic Crash Log Management**:
    - In `AppLog.kt`, clarified historical crash reports as `--- LAST CRASH REPORT (prior session) ---` and added an in-dialog button to clear the stored crash file once inspected.
- **Previous Release**: `v0.28.31-dev` (versionCode 71).
  - **Horizon OS NSO Memory Classification Fix for `rtld` Module Discovery**:
    - Corrected memory state classifications in `crates/memory/src/lib.rs` and `crates/loader/src/nso.rs`: set `.text` and `.rodata` segment memory states to `0x03` (`MemType_CodeStatic`) and `.data` / `.bss` to `0x04` (`MemType_CodeMutable`), matching exact Nintendo Switch Horizon OS kernel definitions.
    - Resolved critical infinite hang in Nintendo SDK runtime linker (`rtld`): `rtld` scans virtual address space via `svcQueryMemory` specifically filtering for `CodeStatic` (0x03) with `R-X` (5) permissions to discover non-rtld modules (`main.nso`, `subsdk*.nso`, etc.). The prior fallback of `0x02` (`MemType_Normal`) caused `rtld` to find zero modules and spin indefinitely without booting.
  - **Supervisor Call (SVC) ABI ID Alignments & System Primitives**:
    - Aligned `SVC_GET_SYSTEM_TICK` to official Horizon OS ID `0x1E` (was previously misplaced at `0x25`). Calculates 19.2 MHz Switch system ticks based on elapsed virtual nanoseconds.
    - Implemented `SVC_GET_PROCESS_ID` (0x24) returning 64-bit process ID.
    - Aligned `SVC_GET_THREAD_ID` to official ID `0x25` (was previously `0x29`).
    - Aligned `SVC_BREAK` to official ID `0x26` with backwards-compatible `0x2C` alias.
    - Implemented `SVC_SET_MEMORY_PERMISSION` (0x02) supporting memory protection updates for `.rodata` and dynamic code pages.
    - Implemented `SVC_GET_INFO` (0x29) supporting core masks, priority masks, alias region addresses/sizes, heap region address/size, total and committed memory sizes, ASLR regions, and deterministic entropy queries required by early nnSdk CRT initialization.
    - Updated `SVC_SLEEP_THREAD` (0x0B) to gracefully handle non-positive timeouts (`ns <= 0`, e.g. `0`, `-1`, `-2`) as thread yields rather than faulting.
  - **Activity Lifecycle & TextureView Shutdown Crash Guard**:
    - Fixed fatal uncaught `RejectedExecutionException` in `ProgramActivity.kt` (`onSurfaceTextureDestroyed`) during activity destruction: wrapped surface detachment and release tasks in `runWorkerTask` with `worker.isShutdown` checks and detached fallback execution, guaranteeing that `NativePrograms.setSurface(null)` and `surfaceTexture.release()` are always safely executed without crashing the main UI thread.
- **Previous Release**: `v0.28.30-dev` (versionCode 70).
  - **Horizon OS Futex Arbitration & Condvar Signaling Fixes**:
    - Fixed critical ABI register mapping in `SVC_WAIT_PROCESS_WIDE_KEY_ATOMIC` (0x1C): aligned X0 (`mutex_addr`), X1 (`key_addr`), X2 (`tag`), and X3 (`timeout_ns`), eliminating inverted queue lookups that previously prevented `SignalProcessWideKey` from matching and waking condition variable waiters.
    - Enhanced `SVC_SIGNAL_PROCESS_WIDE_KEY` (0x1D) with proper mutex requeue semantics: when signaling condition variables, threads waiting on contested mutexes are requeued to the mutex FIFO queue with the contention flag (`0x4000_0000`) set, or granted immediate ownership if the mutex is unheld.
    - Updated `Waiter` and `FutexArbitrator` in `crates/kernel/src/sync.rs` with `tag: u32` preservation, ensuring correct owner thread tags are written to guest memory on `SVC_ARBITRATE_UNLOCK` and wake events.
    - Added dedicated test `test_condvar_wait_signal_requeue_cycle` in `crates/kernel/tests/svc.rs` validating multi-thread condvar wait, signal, mutex requeue, and ownership handover.
  - **Single-Region Fast-Path Memory Access**:
    - Added fast paths in `crates/memory/src/lib.rs` for `AddressSpace::read` and `AddressSpace::write` for single-region spans, avoiding iterator allocations and slicing overhead on every guest load/store.
- **Previous Release**: `v0.28.29-dev` (versionCode 69).
  - **Primed Dark Vulkan Presentation & Frame-Aware Boot Viewport**:
    - Eliminated uninitialized white screen on surface attachment by implementing `clear_initial_frame()` in `LiveRenderer` (`gpu_lab.cpp`), immediately acquiring, clearing to solid `#0a0e14` OLED black, and presenting an initial frame upon swapchain creation.
    - Implemented Android surface extent fallback query using `ANativeWindow_getWidth` / `ANativeWindow_getHeight` when `caps.currentExtent` returns `UINT32_MAX`, clamping dimensions to device-supported image extents and avoiding initialization panics.
    - Added structured `EmulatorGpu` Android logging via `<android/log.h>` across `LiveRenderer`, `program_set_surface`, and frame presentation paths for diagnostics.
    - Made `GameViewportView` frame-aware via `framesPresented`: retains authentic dark console display with scanlines, grid, and `"BOOTING GUEST RUNTIME…"` plus live instruction, core, and MIPS telemetry during early CRT/SDK initialization until real guest frames are delivered via `QUEUE_BUFFER`.
    - Added `FRAMES_PRESENTED` counter in `crates/android-ffi/src/program.rs`, incremented on each completed frame callback and reported in `emulator_program_step_v1` JSON.
- **Previous Release**: `v0.28.28-dev` (versionCode 68).
  - **Eliminated Cosmetic Waveform & Hooked Native Vulkan Display Presentation**:
    - Completely removed the synthetic oscilloscope / sine waveform animation placeholder from `ProgramActivity.kt` (`GameViewportView`).
    - Added 16:9 native display presentation surface (`GameTextureView`) embedded in `ProgramActivity`'s viewport hierarchy, backed by a rounded outline provider (`clipToOutline = true`).
    - Connected `ANativeWindow` lifecycle via `NativePrograms.setSurface(surface)`: automatically creates and tears down a `LiveRenderer` Vulkan swapchain targeting the Android presentation window.
  - **Real Framebuffer Delivery Pipeline via Maxwell 3D & Horizon BufferQueue**:
    - Implemented `ProgramGraphicsBackend` in `crates/android-ffi/src/program.rs`, bridging both `.nro` homebrew and retail `.nsp` program sessions with graphics capability.
    - Exported `emulator_program_set_frame_callback_v1` in `android-ffi`, allowing the engine to deliver rendered guest framebuffers synchronously to the C++ host renderer without large stack copies.
    - Implemented `present_frame` in `LiveRenderer` (`gpu_lab.cpp`), uploading guest framebuffers (RGBA/BGRA) into staging buffers and blitting them to the Vulkan swapchain with aspect-ratio letterboxing.
    - Connected `vi:m` BufferQueue `QUEUE_BUFFER` in `crates/services/src/vi.rs`, routing queued buffer presentations through `HosBinderDriver` to the active graphics backend.
    - Converted `GameViewportView` into a sleek translucent HUD and pause overlay: standby/ready state draws clean display background without fake animation, live execution displays transparent viewport with non-intrusive corner telemetry, and background/pause displays frosted overlay with prominent resume button.
- **Previous Release**: `v0.28.27-dev` (versionCode 67).
  - **Full Mobile Emulator GUI for Program Execution**:
    - Replaced the headless text-mode view in `ProgramActivity` with a full-fledged Switch emulator GUI.
    - Implemented 16:9 Switch display viewport canvas (`GameViewportView`) with 720p presentation (`1280×720 · 60Hz`), active CPU oscilloscope waveform, real-time instruction counters, execution rate telemetry (`MIPS`), program counter (`PC`), and simulated active core (`Core 0..2`).
    - Added on-screen touch controller (Virtual Gamepad) with Nintendo Switch diamond layout (**X**, **Y**, **A**, **B**), full 8-way directional D-pad, shoulder buttons (**L**, **ZL**, **R**, **ZR**), and system buttons (**－**, **＋**) with haptic feedback and show/hide toggle.
    - Added comprehensive emulator action bar: `⏸ Pause` / `▶ Resume`, `⏹ Stop`, `🔄 Restart`, `🎮 Controls` overlay toggle, and `📋 Logs` collapsible diagnostic console.
  - **Graceful Backgrounding, Pause & Resume Lifecycle**:
    - Replaced destructive session cancellation on `onPause()` with non-destructive session pausing.
    - Guest CPU registers, memory, kernel handles, threads, and scheduler state remain completely preserved in memory when putting the app in background or switching tasks.
    - On backgrounding or pausing, the viewport transitions to a frosted pause overlay displaying `⏸ PAUSED` and a prominent, tappable `▶ RESUME` button; returning to the app or tapping Resume immediately continues stepping from the exact instruction where execution was paused.
    - Preserved session continuity during guest synchronization waits (`state == "waiting"`) without prematurely dropping the session.
- **Previous Release**: `v0.28.26-dev` (versionCode 66).
  - **Phase 3 (M6A) Multi-Core Scheduler Simulation & Horizon Services**:
    - 3-core guest scheduler simulation (`active_core: 0..=2`), ideal core and core mask affinity tracking, priority-based round-robin core rotation.
    - Core affinity & priority SVCs: `SVC_GET_THREAD_PRIORITY` (0x0C), `SVC_SET_THREAD_PRIORITY` (0x0D), `SVC_GET_THREAD_CORE_MASK` (0x0E), `SVC_SET_THREAD_CORE_MASK` (0x0F), `SVC_GET_CURRENT_PROCESSOR_NUMBER` (0x10) returning current active core.
    - Shared memory mapping SVCs: `SVC_MAP_SHARED_MEMORY` (0x13), `SVC_UNMAP_SHARED_MEMORY` (0x14).
    - HID subsystem: 0x40000-byte shared memory ring layout for Touchscreen and Npad (Handheld, Player1..Player8) with real `SharedMemoryHandle` IPC relay on `IAppletResource::GetSharedMemoryHandle`, full vibration/controller command set (100–106, 120–126, 200–207).
    - Filesystem Proxy: RomFS hierarchical directory traversal (`DirectoryProxy`, `DirectoryEntry`), transactional SaveData commit stubs.
  - **Phase 4 (M6B) Maxwell 3D GPFIFO Engine & State**:
    - Complete B197 3D method state: 16 vertex streams (`0x1c00..=0x1cfc`), 32 vertex attributes (`0x1160..=0x11dc`), 16 viewports (`0xa00..=0xbf0`), 16 scissors (`0x1800..=0x18fc`), two-sided stencil test (`0x1384..=0x13a4`), independent blend targets (`0x1360..=0x137c`), blend equations (`0x1300..=0x133c`), MRT color targets, semaphores & syncpoints (`0x48..=0x5c`).
    - BC7 texture decompression (modes 0-7, mode 6 RGBA with 4-bit indices, modes 1-5, mode 7) & Tegra X1 TIC/TSC descriptor parsing.
  - **Phase 5 (M6C) Maxwell SM53 Shader Translator & Compute**:
    - Compute stage (`Stage::Compute`) entry points and SPH header parsing in SSA IR and SPIR-V generator.
    - SSA IR opcode coverage expanded: `Subtract`, `Fma`, `FMin`, `FMax`, `Sin`, `Cos`, `Exp2`, `Log2`, `Rcp`, `Rsqrt`, `Sqrt`, integer arithmetic (`IAdd`, `ISub`, `IMul`), bitwise (`BitwiseAnd`, `BitwiseOr`, `BitwiseXor`, `ShiftLeft`, `ShiftRight`), memory loads/stores (`ConstantBuffer`, `GlobalLoad`, `GlobalStore`, `SharedLoad`, `SharedStore`), workgroup barriers (`WorkgroupBarrier`).
    - CPU interpreter evaluator match arms for all new SSA IR opcodes.
  - **Phase 6 (M7A) Host Vulkan Immortalis-G720 Renderer**:
    - Automated compute-to-draw execution/memory barriers (`VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT` -> `VK_PIPELINE_STAGE_VERTEX_INPUT_BIT`).
    - Reverse-Z depth clamping (`depthClampEnable = VK_TRUE`) gated on `features.depthClamp`.
    - Extended dynamic state (EDS) driver fallback with specialized static graphics pipelines.
  - **Phase 7 (M7B) Android ARM64 Native Code Execution (NCE) Scaffolding & 16 KiB Page Alignment**:
    - Verified 16 KiB ELF alignment across `arm64-v8a` and `x86_64` native binaries.
    - All 22+ native engine symbols verified and exported in `android-ffi`.
- **Previous Release**: `v0.28.25-dev` (versionCode 65).
  - Implemented monotonic ticket futex arbitration in `crates/kernel/src/sync.rs` (`FutexArbitrator`) guaranteeing strict FIFO waiter order and immunity to spurious wakeups:
    - `SVC_ARBITRATE_LOCK` (0x1A): Atomic compare-and-swap lock acquisition with contention waiter tagging (`0x4000_0000`).
    - `SVC_ARBITRATE_UNLOCK` (0x1B): Wakes next queued waiter with ownership transfer.
    - `SVC_WAIT_PROCESS_WIDE_KEY_ATOMIC` (0x1C): Atomically releases mutex and queues calling thread with monotonic ticket; re-acquires mutex upon wake.
    - `SVC_SIGNAL_PROCESS_WIDE_KEY` (0x1D): Wakes condition variable waiters in ticket FIFO order.
  - Implemented clean-room `nvnflinger` BufferQueue state machine in `crates/services/src/vi.rs`:
    - Full slot lifecycle (`Free`, `Dequeued`, `Queued`, `Acquired`) across `CONNECT`, `SET_BUFFER_COUNT`, `DEQUEUE_BUFFER`, `REQUEST_BUFFER`, `QUEUE_BUFFER`, `CANCEL_BUFFER`, `DISCONNECT`.
    - Android native window queries: `NATIVE_WINDOW_WIDTH` (1280), `NATIVE_WINDOW_HEIGHT` (720), `NATIVE_WINDOW_FORMAT` (1 RGBA_8888), `NATIVE_WINDOW_MIN_UNDEQUEUED_BUFFERS` (1), pending queued buffers count.
    - Extended `DisplayService` with layer commands (crop, alpha, position, size, indirect layers) and `GetDisplayVsyncEvent` (8225).
  - Enhanced NVIDIA Driver & GPFIFO Pipeline in `crates/services/src/nvchannel.rs` and `crates/services/src/nv.rs`:
    - Supported `NVIOC_CHANNEL_SUBMIT_GPFIFO_3` (`0xc000481b`) alongside `NVIOC_CHANNEL_SUBMIT_GPFIFO` (`0xc0004808`).
    - Added pointer-based `gpfifo` buffer resolution from GPU address space in addition to inline pushbuffers.
    - Added GPU Control ioctls (`/dev/nvhost-ctrl-gpu`): `GET_CHARACTERISTICS` (`0x80044705`) returning GM20B / Maxwell architecture metadata (arch `0x120`, impl `0x0b`, rev `0xa1`, 64 KiB big pages), ZCULL and ZBC stubs.
    - Supported read-only ioctls with receive-only buffers.
  - Added new Horizon System Services in `crates/services/`:
    - Account Service `acc:u0` / `acc:u1` / `acc:e` (`GetUserCount`, `GetUserExistence`, `ListAllUsers`, `OpenUser`, `GetLastOpenedUser`, `IProfile` with username "Player").
    - Performance Management `apm` / `apm:p` (`OpenSession`, `GetPerformanceMode` Handheld).
    - Audio Renderer and Output `audren:u` (`OpenAudioRenderer`, `GetAudioRendererWorkBufferSize`) & `audout:u` (`ListAudioOuts`, `OpenAudioOut` 48 kHz stereo 16-bit PCM).
  - Maintained strict 16 KiB page alignment across `arm64-v8a` and `x86_64` architectures, verified all 22 native engine exports, and passed all Rust and Android unit tests.
- **Previous Release**: `v0.28.24-dev` (versionCode 64).
  - Lifted the artificial 2,000,000 instruction limit for packages in `emulator-android-ffi`, allowing retail games (including Pokémon Legends: Z-A) and NSP packages to run continuously.
  - Optimized step slice to 4096 instructions in `ProgramActivity.kt`, reducing JNI and serialization roundtrip overhead by 4x while maintaining smooth UI updates.
  - Implemented Phase 3 Horizon supervisor calls:
    - `SVC_SET_HEAP_SIZE` (0x01): Allocates, expands, or shrinks guest heap memory at `DEFAULT_HEAP_BASE` (`0x9000_0000`), page-aligned to 4 KiB, managing `AddressSpace` mappings with `MemoryState::Normal` (0x03) and Read/Write permissions.
    - `SVC_SET_MEMORY_ATTRIBUTE` (0x03): Handles memory caching and attribute hints.
    - `SVC_GET_CURRENT_PROCESSOR_NUMBER` (0x10): Returns active CPU core index.
    - `SVC_GET_SYSTEM_TICK` (0x25): Returns monotonic system tick counter derived from scheduler clock.
    - `SVC_GET_THREAD_ID` (0x29): Writes 64-bit thread ID to guest pointer for specified thread handle or current thread.
    - `SVC_BREAK` (0x2C): Captures breakpoint and assertion diagnostics in kernel debug log without halting execution unexpectedly.
    - Multi-thread futex synchronization: `SVC_ARBITRATE_LOCK` (0x1A), `SVC_ARBITRATE_UNLOCK` (0x1B), `SVC_WAIT_PROCESS_WIDE_KEY_ATOMIC` (0x1C), `SVC_SIGNAL_PROCESS_WIDE_KEY` (0x1D) supporting non-deadlocking cooperative locking and condition variable waits.
    - Advertised newly implemented SVCs in `homebrew_config()` SVC capability mask.
  - Enhanced Horizon Visual Interface (`vi`) & presentation pipeline:
    - Implemented `HosBinderDriver` relay service with `TransactParcel` supporting `IGraphicBufferProducer` state machine (`CONNECT`, `REQUEST_BUFFER`, `DEQUEUE_BUFFER`, `QUEUE_BUFFER`, `CANCEL_BUFFER`, `QUERY`).
    - Expanded `DisplayService` to handle `GetRelayService` (100), `ListDisplays` (1000), `OpenDisplay` (1010), `CloseDisplay` (1011), `GetNaturalDisplayResolution` (1020), `CreateStrayLayer` (2020), `DestroyStrayLayer` (2030), `CreateManagedLayer` (2050), `DestroyManagedLayer` (2060), `SetLayerScalingMode` (2101), `ConvertScalingMode` (2102), `OpenSharedLayer` (5202).
    - Registered service port aliases: `vi:u` and `vi:s` -> `ViManagerService`, `nvdrv:a` and `nvdrv:s` -> `NvDriver`, `set` -> `SetSysService`.
  - Maintained strict 16 KiB page alignment across `arm64-v8a` and `x86_64` architectures, verified all 22 native engine exports, and passed all Rust and Android unit tests.
- **Previous Release**: `v0.28.23-dev` (versionCode 63).
  - Resolved `unsupported guest SVC 0x6` encountered during retail NSO execution (Pokémon Legends: Z-A at instruction #1134).
  - Implemented 64-bit Horizon kernel supervisor call `SVC_QUERY_MEMORY` (0x06) adhering strictly to Horizon OS calling convention (register X0 = output MemoryInfo buffer in guest memory, register X2 = virtual address to query; returns X0 = 0 Result success, X1 = 0 PageInfo flags).
  - Added full virtual address space region query mechanism covering static codeset segments (R-X Code/Static, R-- RoData, RW- Data), Stack (0x0B), ThreadLocal (0x0C), Inaccessible (0x10), and unmapped gaps (0x00 Free).
  - Advertised `SVC_QUERY_MEMORY` capability in homebrew config mask.
  - Added option to clear earlier downloaded emulator APKs and updates in Settings under Storage.
  - Added explicit "Clear downloaded update" action in Updates screen when a verified update is ready.
  - Automatically cleans up staging and external download directory files to prevent APK accumulation.
  - Maintained strict 16 KiB page alignment across `arm64-v8a` and `x86_64` architectures, verified all 22 native engine exports, and passed all Rust and Android unit tests.
- **Previous Release**: `v0.28.22-dev` (versionCode 62).
  - Resolved `unsupported A64 instruction 0xf81f0fe1 at 0x101b98` encountered during retail NSO execution (Pokémon Legends: Z-A at instruction #1132).
  - Corrected general-purpose load/store unscaled/pre-index/post-index decoding mask from `0x3f20_0800 == 0x3800_0000` to `0x3f20_0000 == 0x3800_0000`, eliminating the bit 11 mask restriction that previously prevented all pre-indexed load/store forms (`mode == 3`, such as `STR Xt, [sp, #simm]!`) from decoding.
  - Implemented SIMD & FP single-register unscaled immediate, pre-indexed, and post-indexed load/store operations under mask `0x3f20_0000 == 0x3c00_0000` across all operand sizes: 8-bit (B), 16-bit (H), 32-bit (S), 64-bit (D), and 128-bit (Q).
  - Implemented SIMD & FP single-register register-offset load/store operations under mask `0x3f20_0c00 == 0x3c20_0800` (`LDR / STR [Xn, Xm]`).
  - Added vector register accessors (`read_v_u8`, `write_v_u8`, `read_v_u16`, `write_v_u16`) with scalar zero-extension semantics adhering strictly to ARMv8 specification.
  - Maintained strict 16 KiB page alignment across `arm64-v8a` and `x86_64` architectures, verified all 22 native engine exports, and passed all 37 A64 unit tests.
- **Previous Release**: `v0.28.21-dev` (versionCode 61).
  - Resolved `unsupported A64 instruction 0x1a9f17e8 at 0x100338` encountered during retail NSO execution (Pokémon Legends: Z-A at instruction #944).
  - Corrected conditional select decoding mask from `0x7fe0_0c00 == 0x1a80_0000` to `0x3fe0_0800 == 0x1a80_0000`, enabling full support for `CSINC`, `CSINV`, `CSNEG` and compiler aliases `CSET`, `CSETM`, `CINC`, `CINV`, `CNEG`.
  - Implemented A64 add/subtract with extended register `ADD`, `ADDS`, `SUB`, `SUBS` (`0x0b20_0000`) supporting all extend types (`UXTB`, `UXTH`, `UXTW`, `UXTX`, `SXTB`, `SXTH`, `SXTW`, `SXTX`), immediate shifts 0..=4, SP destination/source handling, and compiler aliases `CMP` / `CMN` with extended register.
  - Expanded load/store exclusive instructions to all operand sizes (8-bit, 16-bit, 32-bit, 64-bit) and added full acquire/release exclusive support (`LDAXR`, `STLXR`).
  - Implemented load-acquire and store-release non-exclusive memory operations `LDAR`, `STLR`, `LDARB`, `STLRB`, `LDARH`, `STLRH` (`0x0880_fc00`).
  - Implemented signed load pair instruction `LDPSW` (`opc == 1`) with 32-bit to 64-bit sign extension and corrected signed offset calculation in `LoadStorePair` and `FpLoadStorePair`.
  - Maintained strict 16 KiB page alignment across `arm64-v8a` and `x86_64` architectures, verified all 22 native engine exports, and passed all 30 A64 unit tests.
- **Previous Release**: `v0.28.20-dev` (versionCode 60).
  - Resolved `unsupported A64 instruction 0xdac001ae at 0x1017d0` encountered during retail NSO execution (Pokémon Legends: Z-A at instruction #362).
  - Implemented A64 Data-processing (1 source) instructions: `RBIT` (reverse bits, 32-bit and 64-bit), `REV16` (reverse bytes in 16-bit halfwords, 32-bit and 64-bit), `REV` / `REV32` (reverse bytes in 32-bit words), `REV` (reverse bytes in 64-bit doublewords), `CLZ` (count leading zeros, 32-bit and 64-bit), and `CLS` (count leading sign bits, 32-bit and 64-bit).
  - Implemented ARMv8 architectural `HINT` instructions (including `NOP`, `YIELD`, `WFE`, `WFI`, `SEV`, `SEVL`, `BTI`, `PACIASP`, `AUTIASP`, `PACIAZ`, `AUTIAZ`, `PACIBSP`, `AUTIBSP`, `PACIBZ`, `AUTIBZ`, `PACIA1716`, `AUTIA1716`, `PACIB1716`, `AUTIB1716`, `XPACLRI`), memory barriers (`DMB`, `DSB`, `ISB`), and exclusive monitor clearing (`CLREX`) under mask `0xffff_e01f == 0xd503_201f`.
  - Expanded bitfield operations to support `BFM` (`opc == 1`), enabling `BFI` (Bitfield Insert) and `BFXIL` (Bitfield Extract and Insert Low) with destination register bit preservation.
  - Implemented register extraction instruction `EXTR` (`0x1380_0000` / `0x9380_0000`) for 32-bit and 64-bit concatenated extraction and rotation.
  - Implemented add/subtract with carry instructions `ADC`, `ADCS`, `SBC`, `SBCS` (`0x1a00_0000`) with full NZCV carry-in and borrow flag evaluation.
  - Implemented conditional compare instructions `CCMP` and `CCMN` (both register and immediate variants) under mask `0x3fe0_0410 == 0x3a40_0000` with condition evaluation and default immediate NZCV setting.
  - Expanded 3-source multiplications to support signed and unsigned wide multiplications `SMADDL`, `SMSUBL` (including `SMULL`, `SMNEGL`), `UMADDL`, `UMSUBL` (including `UMULL`, `UMNEGL`), and high-word multiplications `SMULH`, `UMULH`.
  - Maintained strict 16 KiB page alignment across `arm64-v8a` and `x86_64` architectures, verified all 22 native engine exports, and passed all 26 A64 unit tests.
- **Previous Release**: `v0.28.19-dev` (versionCode 59).
  - Resolved `unsupported A64 instruction 0xd63f0020 at 0x1000bc` encountered during retail NSO execution (Pokémon Legends: Z-A).
  - Implemented A64 unconditional register branch instructions: `BLR Xn` (`0xd63f0000 | (rn << 5)`), `BR Xn` (`0xd61f0000 | (rn << 5)`), and `RET Xn` (`0xd65f0000 | (rn << 5)`).
  - Implemented test bit and branch instructions `TBZ` / `TBNZ` (`0x3600_0000` / `0x3700_0000`) for conditional branching based on tested bit values.
  - Implemented conditional select instructions `CSEL`, `CSINC`, `CSINV`, `CSNEG` (unlocking compiler aliases `CSET`, `CSETM`, `CINC`, `CINV`, `CNEG`).
  - Implemented integer multiply instructions `MADD`, `MSUB` (including `MUL`, `MNEG`), integer divide `UDIV`, `SDIV`, and register variable shifts `LSLV`, `LSRV`, `ASRV`, `RORV`.
  - Implemented logical immediate instructions with bitmask decoding `AND`, `ORR`, `EOR`, `ANDS`.
  - Expanded memory load/store operations to support 8-bit (`STRB`, `LDRB`, `LDRSB`), 16-bit (`STRH`, `LDRH`, `LDRSH`), 32-bit (`STR`, `LDR`, `LDRSW`), 64-bit (`STR`, `LDR`), unscaled `LDUR` / `STUR`, pre/post-indexed addressing, and register offset addressing `[Xn, Xm]`.
  - Corrected retail NSO startup registers in `Session::from_exefs_with_services` to initialize `x0 = 0`, `x1 = MAIN_THREAD_HANDLE` (0x100), and write `MAIN_THREAD_HANDLE` to `TLS_PAGE + 0x110` according to Nintendo Horizon OS process launch conventions.
- **Previous Release**: `v0.28.18-dev` (versionCode 58).
  - Resolved `invalid loader input: failed to parse NSO module 'rtld': invalid loader input: NSO section SHA-256 hash mismatch` when loading commercial Switch NSP packages (including Pokémon Legends: Z-A).
  - Corrected NSO0 section SHA-256 hash offsets in the header from `0x70 + i * 0x20` to `0xA0 + i * 0x20` (Text hash at 0xA0..0xC0, RoData hash at 0xC0..0xE0, Data hash at 0xE0..0x100) per Nintendo Horizon NSO0 header specifications.
  - Properly authenticated decompressed section digests against header digests when hash checking flags (bits 3, 4, 5) are active.
  - Added unit test coverage validating SHA-256 hash calculation and verification at offset 0xA0, as well as rejection of corrupted section payloads.
- **Previous Release**: `v0.28.17-dev` (versionCode 57).
  - Resolved `invalid loader input: ExeFS contains no valid NSO modules` on commercial Switch NSP game packages.
  - Fixed NSO0 header flags offset to `0xC` (per Horizon NSO0 format specification; retaining `0x8` for backwards compatibility) ensuring compressed retail NSO sections are properly recognized and decompressed with LZ4.
  - Removed strict page-multiple restriction on NSO section decompressed sizes, properly page-aligning memory regions during load.
  - Increased maximum image file size to 256 MiB and memory size to 512 MiB to accommodate commercial game executables.
  - Added path normalization (`Pfs0Archive::normalize_filename`) stripping leading slashes, `./`, `exefs/`, nulls, and whitespace during file extraction and lookup.
  - Expanded ExeFS candidate executable names (`rtld`, `nnrtld`, `main`, `program`, `application`, `sdk0`, etc.) and prevent silent suppression of NSO parsing errors during fallback archive scanning.
  - Updated `open_exefs()` so non-executable logo partitions (containing `NintendoLogo.png` / `StartupMovie.gif`) do not overwrite or mask primary ExeFS decryption errors.
  - Enhanced ExeFS error reporting to detail archive file inventory (filenames, sizes, magic headers) when no valid modules are detected.
- **Previous Release**: `v0.28.16-dev` (versionCode 56).
  - Resolved `invalid loader input: invalid PFS0/HFS0 magic` on Hierarchical SHA-256 PartitionFS (ExeFS) and CNMT sections.
  - Implemented `NcaFsHeader::data_region()` to parse data layer offsets from `HierarchicalSha256Data` (skipping layer 0 SHA-256 hash block tables) and IVFC levels.
  - Updated `open_exefs()` and `parse_cnmt()` to slice decrypted payloads by `data_region()` to locate the inner PFS0 archive.
  - Updated `decrypt_section()` candidate key testing to verify magic at `data_region.offset` using the corresponding offset CTR counter.
  - Added fallback in `ExeFsProgram::parse()` and `parse_cnmt()` to scan for `PFS0`/`HFS0` at 0x200-aligned sector boundaries in un-sliced payloads.
- **Physical Device Telemetry (Issue #15)**:
  - Latest report: `1794318272960-44c3d786`, app version `0.28.6-dev` on `Mali-G720-Immortalis MC12`.
  - Diagnostics: 269/275 checks passed, 65/66 visible patterns passed.
  - Normalized-position candidate path passes all 23 checks (`normalized-position-texture-*` and `normalized-inset-*`) and all 11 candidate visible patterns (Variants 55–65) with 0 mismatched pixels.
  - Issues #5–#15 (0.27.6-dev through 0.28.6-dev) all have the same strict result. The baseline projected texture and five controls fail; candidate passes. Four baseline pixel mismatches match colors predicted by captured UVs. No new version-specific GPU regression is confirmed.

---

## Delivered Milestones

1. **Loader & File Formats**:
   - Clean-room PFS0 partition archive parser in [`crates/loader/src/pfs0.rs`](file:///root/projects/emulator/crates/loader/src/pfs0.rs).
   - NPDM metadata parser in [`crates/loader/src/npdm.rs`](file:///root/projects/emulator/crates/loader/src/npdm.rs) (`META` header, Title ID, product code, main thread priority, core affinity, stack sizing).
   - ExeFS program loader in [`crates/loader/src/exefs.rs`](file:///root/projects/emulator/crates/loader/src/exefs.rs) (sequential loading and mapping of `main.npdm`, `rtld.nso`, `main.nso`, `subsdk*.nso`).
   - Dynamic ELF relocation engine in [`crates/loader/src/reloc.rs`](file:///root/projects/emulator/crates/loader/src/reloc.rs) (`R_AARCH64_RELATIVE`).

2. **Horizon OS Services**:
   - `sm:` Service Manager registration and dispatch.
   - `set:sys`: `GetLanguageCode` (AmericanEnglish), `GetRegionCode` (USA) in [`crates/services/src/setsys.rs`](file:///root/projects/emulator/crates/services/src/setsys.rs).
   - `time:s` / `time:u`: Steady clock `GetCurrentTime` in [`crates/services/src/timesys.rs`](file:///root/projects/emulator/crates/services/src/timesys.rs).
   - `fsp-srv`: Filesystem proxy service (RomFS, SaveData mounts, `IFileSystem` proxy) in [`crates/services/src/fspsrv.rs`](file:///root/projects/emulator/crates/services/src/fspsrv.rs).
   - `vi:m`: Visual interface manager (`GetDisplayService`, `OpenDisplay`, `GetNaturalDisplayResolution` 1280x720, `CreateStrayLayer`) in [`crates/services/src/vi.rs`](file:///root/projects/emulator/crates/services/src/vi.rs).
   - `appletAE` / `appletOE`: Applet manager (`GetAppletResourceUserId`, `GetOperationMode`, `GetPerformanceMode`) in [`crates/services/src/applet.rs`](file:///root/projects/emulator/crates/services/src/applet.rs).
   - `hid`: Human Interface Device service (`CreateAppletResource`, `ActivateDebugPad`, `SetSupportedNpadStyleSet`, `SetSupportedNpadIdType`, `ActivateNpad`) in [`crates/services/src/hid.rs`](file:///root/projects/emulator/crates/services/src/hid.rs).

3. **AArch64 Execution Engine**:
   - PC-relative addressing (`ADR`, `ADRP`).
   - Logical shifted register operations (`AND`, `BIC`, `ORR`/`MOV`, `ORN`, `EOR`, `EON`, `ANDS`, `BICS`).
   - Bitfield extraction and sign extension (`UBFM`, `SBFM`).
   - Atomic exclusive load/store (`LDXR`, `STXR` 32-bit and 64-bit).

4. **NCA3 Metadata & Section Decryption Engine**:
   - Clean-room decrypted main-header parser in `crates/loader/src/nca.rs`.
   - Parses distribution/content fields, key-generation metadata, program/rights IDs, four indexed section entries, encrypted key area (`0x300..0x340`), and stored filesystem-header hashes.
   - Filesystem section header parser (`NcaFsHeader`) reading version, filesystem type, hash type, encryption type, and 8-byte section counter (`section_ctr`).
   - Verified section filesystem header SHA-256 integrity checks against main header stored hashes via `verify_fs_header_hashes()`.
   - Big-endian AES-CTR counter generation via `make_section_ctr` using the format-specific 8-byte reversed section counter prefix and media offset block index.
   - Section payload decryption via `decrypt_section()` supporting title-key content keys and key-area unwrap via AES-128-ECB. Sixteen NCA unit and integration tests pass. Details: [`docs/nca-parser.md`](docs/nca-parser.md).

5. **Crypto foundations**:
   - Clean-room dependency-free `emulator-crypto`: AES-128 block encrypt/decrypt, ECB decrypt, explicit-counter CTR, full-block XTS, FIPS 180-4 SHA-256 digest engine, and bounded `name = hex` key-file parsing with redacted debug output.
   - AES-128 FIPS 197, CTR SP 800-38A, XTS known-answer, and SHA-256 NIST test vectors pass. Lookup-table AES is not constant-time and is not production-hardened.

6. **Phase 1 (M5A) Delivered - NCA3 Decryption, RomFS & ExeFS Integration**:
   - Clean-room RomFS parser supporting hierarchical directories, file tables, and IVFC (Hierarchical Integrity) level extraction in `crates/loader/src/romfs.rs`.
   - Clean-room LZ4 block decompression in `crates/loader/src/lz4.rs` for retail compressed NSO modules.
   - NSO loader now handles compressed `.text`, `.rodata`, `.data` sections and verifies SHA-256 digests.
   - Multi-module ExeFS program loading and dynamic relocation support integrated with NPDM stack sizing in `Session::from_exefs`.
   - Full NCA3 container execution in `Session::from_nca`: header XTS decryption, integrity verification, ExeFS module loading, and RomFS mounting into `fsp-srv`.
   - CLI command `run-nca` in `crates/cli` for running decrypted/encrypted NCA game programs directly.

7. **Phase 2 (M5B) Delivered - AArch64 Floating Point & NEON Vector Engine**:
   - Extended `Cpu` with 32 128-bit vector registers `v: [u128; 32]`, `fpcr`, and `fpsr`.
   - Scalar FP arithmetic: `FADD`, `FSUB`, `FMUL`, `FDIV`, `FMAX`, `FMIN`, `FMAXNM`, `FMINNM`, `FNMUL`.
   - Scalar FP unary ops: `FMOV`, `FABS`, `FNEG`, `FSQRT`.
   - Fused multiply-add/sub: `FMADD`, `FMSUB`, `FNMADD`, `FNMSUB`.
   - Float comparison: `FCMP` (register and zero), updating architectural NZCV condition flags.
   - Conversions: `FCVT` (f32 <-> f64), integer conversions (`FCVTZS`, `FCVTZU`, `SCVTF`, `UCVTF`), and general/FP moves (`FMOV`).
   - SIMD & FP memory operations: `LDR` / `STR` for S (32-bit), D (64-bit), and Q (128-bit) registers with immediate scaling.
   - SIMD & FP pair operations: `LDP` / `STP` for S, D, and Q registers with pre/post-indexing.
   - NEON 128-bit vector bitwise logic: `AND`, `BIC`, `ORR`, `ORN`, and `EOR`.

8. **NSP Package Container & Decryption Engine**:
   - Clean-room NSP (Nintendo Submission Package / PFS0) parser in [`crates/loader/src/nsp.rs`](file:///root/projects/emulator/crates/loader/src/nsp.rs).
   - Ticket (`.tik`) parser in [`crates/loader/src/ticket.rs`](file:///root/projects/emulator/crates/loader/src/ticket.rs) supporting RSA-2048, RSA-4096, and ECDSA signature types.
   - Common title key unwrapping via AES-128-ECB decryption using `titlekek` matching master key revision; dynamic key registration into `KeyFile`.
   - CNMT (`PackagedContentMeta`) parser in [`crates/loader/src/cnmt.rs`](file:///root/projects/emulator/crates/loader/src/cnmt.rs) extracting Content IDs and mapping Program/Control/LegalInformation NCAs from `.cnmt.nca`.
   - Full package execution via `Session::from_nsp`: ticket import, CNMT program resolution, NCA3 header XTS decryption, ExeFS CTR decryption, RomFS mounting, and guest code execution.
   - CLI command `run-nsp` in `crates/cli` with `--keys` and `--titlekeys` support. Details: [`docs/nsp-parser.md`](docs/nsp-parser.md).

---

## Canonical Pokémon Legends: Z-A Execution Roadmap

The complete clean-room master plan for booting and running Pokémon Legends: Z-A on the Realme GT 7 Dream Edition (Arm Immortalis-G720) is documented in [`docs/pokemon-legends-za-plan.md`](file:///root/projects/emulator/docs/pokemon-legends-za-plan.md).

The implementation roadmap is structured into eight concrete milestones:
1. **Phase 1 (M5A) - NCA3 Decryption, Key Hierarchy & RomFS**: [DELIVERED]
2. **Phase 2 (M5B) - AArch64 Floating Point & NEON Vectors**: [DELIVERED]
3. **Phase 3 (M6A) - Horizon OS Multi-Core Kernel & Services**: 3-core guest scheduler simulation, user-space futex arbitration (`svcWaitProcessWideKeyAtomic`), full `fsp-srv`, `vi:m`/`nvnflinger` BufferQueue presentation, `hid` controller ring buffers, `audren:u` audio mixing, and `nvdrv` GPFIFO submission.
4. **Phase 4 (M6B) - Maxwell 3D GPFIFO Engine & State**: GPFIFO pushbuffer parsing (methods, gather buffers, call/return), full B197 3D state machine (16 VBs, 32 attrs, two-sided stencil, MRTs, independent blend), TIC/TSC samplers, and syncpoint semaphores.
5. **Phase 5 (M6C) - Maxwell SM53 Shader Translator & Compute**: Full SM53 opcodes, typed SSA IR, compute workgroup shared memory (`LDS`/`STS`), `BAR.SYNC`, perspective-correct fragment interpolation (`IPA`), and SPIR-V 1.3 emission.
6. **Phase 6 (M7A) - Host Vulkan Immortalis-G720 Renderer**: Compute-to-draw skinning barriers (preventing post-menu black screens), EDS capability-gated static pipeline fallback, GPU compute BCn decompression to ASTC/RGBA with retained GOB backing, and Reverse-Z depth clamping.
7. **Phase 7 (M7B) - Android ARM64 Native Code Execution (NCE)**: Host direct execution on Dimensity 9400e Cortex cores, 16 KiB-aligned virtual address space, and fast SVC signal interception (>60 MIPS/core).
8. **Phase 8 (M8) - Pokémon Legends: Z-A Acceptance Campaign**: Staged verification (Title Boot -> Menu -> Post-Menu Intro -> Lumiose City 3D Exploration -> Save/Load Durability at 30 FPS).

---

## Next Planned Steps (In Exact Priority Order)

0. **Z-A host smoke checkpoint (2026-11-16, uncommitted)**: the sandboxed `smoke` now runs the full 3e9-step budget with no fault (was: svcBreak after 43M steps). Fixed along the way: NPDM META layout (system resource size, stack size, ACI0 program ID), `svcMapPhysicalMemory`/`svcUnmapPhysicalMemory` (0x2C/0x2D), 6 GiB heap region, real used/pool memory info, `GetInfo` unknown types now fail with 0xf001, A64 crypto extension (SHA1/SHA256/AES, KAT-tested), LDXP/LDAXP/STXP/STLXP, `time:u` and `hid` command tables, IPC buffer modes 1/3, IVFC level table offset (0x10, not 0x0C), lazy AES-CTR `SectionStorage` + fsp-srv `IStorage` (RomFS is never decrypted up front; Android hands over its mmap). New diagnostics: `run-nsp --disasm HEXADDR:COUNT --peek HEXADDR:COUNT` (also on `smoke`) and a frame-pointer backtrace in the run report.
   - **2026-11-17 follow-up (uncommitted)**: the `0x61b9750` loop was a spin lock clobbered by **PRFM decoded as a 32-bit store** (size=3/opc=2 fell through the load/store table). Fixed for unsigned-imm, PRFUM and register forms; writeback forms are rejected. Then fixed, in order: `svcWaitForAddress`/`svcSignalToAddress` (0x34/0x35, all three arbitration types, timed-out waiters pruned); `svcWaitProcessWideKeyAtomic` now writes 1 to the key (without it guest condvar signals never reach the kernel → lost wakeups); **real exclusive monitor** (LDXR/LDXP reserve address+size+value, STXR/STXP fail without a live matching reservation, CLREX, SVC entry and every thread switch clear it; previously STXR always succeeded, corrupting guest mutexes across preemption); transfer-memory cap raised to 1 GiB (leases share backing); `ISelfController` 44 `CreateManagedDisplaySeparableLayer` (layers 1 and 2; bogus cmd 41 removed); `IApplicationDisplayService` rewritten to the real command numbers (100/103 relay binder, 101/102 distinct system/manager sub-services, 1000 ListDisplays, 1010/1011/1020, 1102 resolution, 2020 OpenLayer and 2030 CreateStrayLayer writing a native-window parcel to the B buffer, 2021/2031/2101, 5202 vsync event). Run report now lists every thread's saved state and resolves `WaitSynchronization` handles to their origin (`Kernel::thread_summaries`, `Kernel::describe_handle`).
   - **Current Z-A stop (87.2M steps)**: after OpenLayer the SDK's native-window parser (`0x64c1860`, called via import stub `0x66c7100`) returns vi result `0x272` (module 114, desc 1) and the game aborts through `SetTerminateResult` + `svcBreak`. Either the parcel deserializer (`bl 0x66c7230`) rejects the header or `readStrongBinder` returns null (branch to `0x64c19fc`). Our parcel = 16-byte header {data_size 0x28, data_offset 0x10, objects_size 0, objects_offset 0x38} + 0x28-byte object {2, 1, binder id, 12 zero bytes, "dispdrv\0", 8 zero bytes}. A `(len, fd_count)` prefix variant made no difference. **Next**: disassemble the import targets of `0x66c7230` / `0x66b7a70` (peek their GOT slots like `0x6c02830`) to learn the exact layout the reader expects, then fix the binder `TransactParcel` encoding (`id, code, flags` + A/B parcels; the current HosBinderDriver reads a made-up layout), then add a periodic vsync source (5202's event starts signaled but is never re-signaled).
   - **2026-11-17 second pass (uncommitted)**: OpenLayer parcel now lists its flat binder in the objects table (guest `Parcel::readObject` requires it). nvdrv command numbers fixed (11 Ioctl2, 12 Ioctl3, 13 SetGraphicsFirmwareMemoryMarginEnabled; 13 was wrongly an ioctl) and ioctls accept auto-select (A+X / B+C) buffers via `ServiceContext::require_auto_buffers`; Ioctl3 inline output for GET_CHARACTERISTICS (real 0xc0b04705 + 0xA0 nvgpu struct), GET_TPC_MASKS 0xc0184706, AS GET_VA_REGIONS 0xc0404108. Real ZCULL_GET_INFO/ZBC codes. AS: explicit VA range {start,end,split} on INITIALIZE, ALLOC_SPACE/FREE_SPACE reservations, big-page (64K/128K) and FIXED_OFFSET|CACHEABLE maps, any PTE kind. nvmap: sizes page-rounded, CPU address only 4K aligned, GET_ID/FROM_ID, import cap 4 GiB (bookkeeping only). BIND_CHANNEL may precede SET_NVMAP (submit needs both). New `services::binder`: real parcel codec + IGraphicBufferProducer queue (CONNECT/DISCONNECT/SET_PREALLOCATED/DEQUEUE/REQUEST/QUEUE/CANCEL/QUERY; others fail explicitly; frames presented and released at queue time); `IHOSBinderDriver` 0/3 use A/B / auto buffers, 2 returns an event. Guest thread cap 16 -> 256 (TLS for ids >= 16 at `0x7f_f000_0000`).
   - **Current Z-A state**: full 3e9-step budget with no fault (1292 s, 2.3 MIPS); main thread blocked in a wait after binder setup. Still failing explicitly / open: MAP_BUFFER_EX flag 0x100 (remap, handle 0) -> NOT_SUPPORTED, `GET_GPU_TIME` 0x80084714 (needs a guest tick in `ServiceContext`), `/dev/nvhost-tsg-gpu` and `/dev/nvhost-prof-gpu` opens -> NOT_SUPPORTED. **Next**: find what thread 0 waits on (`describe_handle` in the report), periodic vsync signal, then GPFIFO submissions from NVN.
   - **Device verification pending**: released as `v0.28.39-dev` (versionCode 79) for a phone run.
   - **2026-11-17 third pass (v0.28.40-dev)**: the post-binder "hang" was **scheduler starvation**, not a lost wakeup. `best()` always started at `active_core`, which never advanced, and every idle core's migration pick was the same globally best thread, so one busy prio-44 any-core thread (Z-A thread 15, polling its job list) monopolized the machine; workers pinned to cores 1/2 and lower-priority any-core workers never ran (summary showed them `runnable` at their entry PC with `lr=0`). Now each round assigns every simulated core a distinct runnable thread (its ideal-core queue first, then a migrated thread no other core holds) and quantum expiry rotates the active core; `svcSleepThread(0)` stays on its core, -1/-2 also give up the slice. The run report prints `core=ideal/mask` per thread. Also FRECPE/FRSQRTE (vector + scalar, bit-exact Arm estimate tables; FPCR.FZ not modelled). Result: SVCs 570 -> 10.2k, IPCs 185 -> 896 within 1.1e9 steps.
   - **Current Z-A stop (1.12e9 steps, main thread)**: deliberate guest null-deref at `0x26102b0` (`movz w8,#0x68; ldr x0,[x8]`), reproducible on host in ~2.5 min (`dump_inbox.py smoke --max-steps 1200000000`). Root cause traced with the new `--watch` write watchpoint: the empty slots `+0x0/+0x8` are normal (zeroed by memset from `0x2624804`, only `+0x10/+0x18` are filled from `0x265276c`). `0x26101f0` tries candidates in order `+0x10,+0x8,+0x0` (offset table at `0x3df39a0` = `{0x10,0x8,0}`) and calls `0x2658eb0` on each; candidate `+0x10` (`0x2304686b40`) fails there. `0x2658eb0` is a **shader-binary version check**: it calls the NVN device-get-integer function (via the table at `[0x3dece30]`) for properties `0x2f, 0x2e, 0x31, 0x30` and compares the binary's version (`[sp+32]`/`[sp+36]`) against that min/max range, returning 3 when out of range. **Next**: find where the game's NVN layer gets those four integers (probably nvdrv GetCharacteristics / a GPU-info ioctl or a constant table keyed on the GPU arch we report). Then make our reported GPU info (arch/impl, SM version) match what a Switch would report, so the GLSLC binary version check passes.

1. **Horizon VI BufferQueue & Presentation Pipeline (Phase 3 / M6A)**:
   - Implement clean-room `nvnflinger` BufferQueue state machine (`Connect`, `RequestBuffer`, `QueueBuffer`, `DequeueBuffer`).
   - Connect buffer presentation to the Android Vulkan swapchain / `ANativeWindow`.

2. **NV Channel GPFIFO Submission Pipeline (Phase 4 / M6B)**:
   - Support `NVIOC_CHANNEL_SUBMIT_GPFIFO` command buffer submission.
   - Wire guest command stream decoding directly into the host Vulkan command processor.

3. **Multi-Thread Futex Synchronization (Phase 3 / M6A)**:
   - Implement monotonic ticket arbitration for `svcWaitProcessWideKeyAtomic` and `svcSignalProcessWideKey` preventing post-menu deadlock in Trinity Engine.
