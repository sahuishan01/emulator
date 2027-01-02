# Drawing on the host graphics device

Status: colour, depth, stencil, several targets and stores, whose results stay on
the device for a submission. Tested on software Vulkan; only the first version,
which kept nothing on the device, was seen working on one phone (see Physical
evidence).

## Contract

The reference rasterizer in `crates/gpu` stays complete. A device can only
replace the pixel work of a whole draw, never part of one.

1. `methods.rs` opens a collector (`accel::begin`). The vertex program, culling
   and state validation run as usual on the CPU.
2. `layered.rs` offers each visible triangle instead of shading it.
3. The collected draw goes to the device. If anything is unsupported or fails,
   the draw is repeated on the CPU. The guest cannot see a refusal.

`crates/shader/src/translate.rs` turns the fragment program into SPIR-V.
`crates/android-ffi/src/draw_device.rs` passes a request over the C callback to
`native/gpu-lab/src/draw_device.cpp`, which owns all Vulkan objects. The device
is stopped for the session after 3 errors without a successful read between them.

## Results stay on the device

`resident.rs` keeps up to 256 images, or 768 MiB of them, for each address space.
A list shorter than one picture needs would replace every image just before its next use.

- A draw publishes its writes in order like any other, but their bytes are
  fetched only when something reads them. A later draw to the same image makes
  unread earlier bytes obsolete, so they are never fetched.
- A later draw samples the image itself if address, layout, size and format are
  equal. An array view needs one image for every layer; the device copies those
  that changed into one array image.
- A clear of all bits also fills the image (`device-cleared`), so the next draw
  does not load it again. The device copies the stored texel, never a converted
  clear value, so the bits are exact in every format. The clear is
  then a result like any other: memory owes its bytes to the image, and they
  are not written on the CPU unless something reads them.
- A clear of only the depth or only the stencil does the same with that part, if
  the image holds the region already (`device-cleared-part`). Colour clears of
  some channels, and stencil clears of some bits, still go through the CPU and
  drop the image as below.
- Samples that pass are counted on the device and added up there. The number is
  read when the guest's report needs it (`device-count`), not after each draw.
  Up to 0.28.64 every draw was submitted and waited for because of this.
- Textures are uploaded once and kept (least recently used first out) until
  their memory changes.
- An image is dropped as soon as any other write reaches its memory.
- Images outlive their submission. What nobody has read by its end is not
  fetched: guest memory owes those bytes to the image
  (`emulator_memory::owe`), and the first access to them, by the guest or by
  the reference renderer, fetches them. Later draws and full overwrites cancel
  the debt. At most 1,024 results, or 768 MiB of images, are owed at a
  time; the oldest is fetched then.
- At the start of a submission an image is kept only if nothing wrote to its
  memory since (`Watch`, by pages) and its addresses still mean the same
  memory (`device-resumed`).
- A prepared submission may still be dropped, so an image of an earlier one is
  never changed: it is copied on the device first (`device-copied`), or
  replaced by a new one if the draw or clear covers all of it.
- If the device is lost, the whole submission is prepared again on the CPU.
  Results of earlier submissions that memory still waited for are gone and
  counted (`device-lost-result`); memory keeps its older bytes there.
- An image with an infinity is loaded again in the next submission, as stores
  that blend need to know whether there still is one. An infinity that a draw
  itself produces is only noticed once the image is loaded again.

`resident_scene.rs` checks this with random mixes of draws, clears, copies and
uploads over surfaces that alias each other.

## Pixel stores

A fragment program that stores to the pixel it covers, in at most four constant
layers of RGB11 images, gets one colour output for each layer (`pixel_store.rs`).
A store writes `(rgb, 1)`, no store writes zero, and the blend factors
`(1, 1 - alpha)` keep the old texel where nothing was stored. Values set under a
guard are known to a store under the same guard, as long as the predicate does
not change.

Other stores, and the atomic maximum, write storage images: RGB11 and R32, up to
four images, computed coordinates and layers allowed. The order of storage writes
by different fragments is undefined here, as it is on the console.

Refused: more than four images (`store-targets`), a handle that is not a constant
(`store-handle`), other forms (`store-form`), and storage writes together with a
depth or stencil test.

## Colour targets

A draw may have up to four colour targets on the device, in any slots, with their
own formats, masks and blend state. An output for a slot that is unbound or fully
masked goes nowhere. A bound target the program does not declare is unchanged.
An output that is routed to another live slot is refused (`pixel-mrt`). sRGB
targets are supported.

Twelve formats can be blended, with 16-bit float and single-channel ones among them.
`several_targets_get_what_each_would_alone` compares 96 cases with the reference. A device that
cannot blend a format leaves the draw to the CPU (`refused-device-format-…`).

Constant colour rendering (method `0xf40`) is not implemented. In experimental mode a draw
without a colour target passes, because it has no colour to replace. Any other is
skipped and named `constant-color-<format>-by-<method>`.

## Depth and stencil

Depth tests, depth writes and exported depth run on the device, also without any
colour target. Stencil needs a D24S8 image; a device without that format leaves
those draws on the CPU. A submission that uses memory as depth and as something
else is refused at its end (`DrawInputFeedback`).

Not checked against hardware: depth is clamped to the viewport's range, and the
console's early-depth hints are ignored because they must not change the result.

## Textures

- 2D, arrays, cubes with levels, and volumes. Cube edges filter across faces, as
  devices do; the reference does the same.
- 16-bit and 32-bit pairs that hold integers and floats in one format (guest
  formats 0x0d, 0x0e) are uploaded as pairs of floats. A program that reads an
  integer channel gets a variant that turns the float back into the integer.
- Integers of 8 bits (`R8_UINT`, TIC format 0x1d) are R8 images on the device, as
  targets and as textures. Variants of the programs convert them, so a target can
  be sampled later without leaving the device. Other unsigned integers of 8 or 16
  bits are uploaded as floats. All of them are sampled without a filter.
- Texture levels chosen from derivatives use 2x2 quads on both sides.
- If constants prove that a draw reads a single level of a texture
  (`reach::levels`), only that level is bound, as an image of its own, and the
  program reads its level zero (`texture-one-level`). So a chain of levels can be
  made from the one before, all of them bound, without the draw reading its own
  target.
- A texture whose levels are all images of the device is put together there, with
  one copy for each level that changed (`device-sampled-levels`).
- A volume whose slices were drawn one by one is put together the same way, with
  one copy for each slice that changed (`device-sampled-slices`). Its blocks must
  lie exactly where those of the slices do.
- If only some layers or levels of a texture are images of the device, the others are
  loaded from memory as images of the same format and put together with them
  (`device-sampled-mixed`). Loaded ones are kept while memory has the same texels, at
  most 64 or 64 MiB (`device-loaded-level`).
- A draw of at most one pixel may read its own target: it reads before it writes,
  so it sees the color from before the draw (`device-own-texel`). Exposure that
  adapts over time works like this. The device reads a copy. Other draws that read
  what they write are refused and named (`feedback-*`).
- A target can be wider than the level it holds, because rows are stored in
  whole blocks. The device copies the part that belongs to the level.
- A view of depths (formats 0x29 to 0x2b and 32-bit floats) samples the depth
  image itself (`device-sampled-depth`). If the device cannot filter that format,
  the draw that asks for it runs on the CPU (`device-depth-filter`), and later
  filtered views get the depths uploaded as floats.
- A view of packed words (formats 0x0d and 0x0e) of which the draw reads only the
  depth also uses the device's depth image. The program makes the 24-bit integer
  from the fraction, where devices may be one unit off. If the draw reads only the
  stencil, the device copies those bytes to an image of their own
  (`device-sampled-stencil`), which is exact. Reading both still takes the words
  from memory.
- A border colour is used on the device only if it is one of Vulkan's three fixed
  colours after the swizzle.
- `reach.rs` proves which reads cannot run with the constants of a draw. Only
  textures of such reads may be missing or invalid; they get a placeholder that
  nothing samples (`texture-unreached`).
- If a path exists that avoids the reads, the texture gets a placeholder and a
  variant of the program marks a word when a pixel does read it
  (`texture-marked`). If the word is set after the submission, nothing of it is
  published. It is prepared again (`unresolved-read`, `prepared-again`), and that
  program never guesses again. A texture that every path reads stays an error.
- Decoded textures are cached up to 192 MB.

## Vertex programs

Status 2027-01-01: `vertex_programs_on_a_device_agree` passes on a software Vulkan device
(Mesa, on GitHub). In build 113 a phone ran about 170 such draws per picture of a heavy
scene without a failure, but left about 1,285 to the CPU: a self-check that met a draw outside
the screen gave up on that pair of programs. Without self-checks the pair stays on the device.

- An indexed draw of two or more triangles can leave its vertex program to the device.
  A program that loads from global memory needs eight, as finding the addresses costs more than
  a few vertices.
  `translate_vertex_bound` translates it, and `accel.rs` pairs it with the fragment program
  (`HostProgram::behind`). A pair has its own self-check.
- `layered::raster` then runs no vertex. One triangle that covers the target stands for the
  whole draw, so that all other state is validated as usual. The attributes of every vertex
  are fetched once on the CPU and sent with the indices. The device culls and clips.
- An attribute is read in one piece if the range of the draw has at most 64 vertices for each
  index (`vertex_span`), and otherwise vertex by vertex (`vertices-read-alone`).
- Depths may also be clamped to zero and one with the near and far planes open
  (`depthClamp` of Vulkan). Any other depth range keeps the vertices on the CPU, as
  `vertices-here-depths-<visible>-culled-<culled>-clamp-<clamp>`.
- `vertices-here-*` names the first reason why a draw of enough triangles did not qualify,
  and `vertices-here-few` counts the draws of fewer triangles. Reports contain both.
- The program may read textures, at level 0, if the device can sample their format
  (`vertices-read-textures`, phase `vertex-textures`). Integer textures keep the draw on the
  CPU (`texture-integers`), and so do gathers.
- The CPU keeps the draw if the program exports a layer or loads from addresses without
  known limits; if pixels store, read a flat varying or need the
  side of a triangle without culling; with depth bias, conservative fill or a visible depth
  range other than zero to one; or if both stages need more than 16 constant banks.
- If the device path fails for a draw, the same draw is prepared again with CPU vertices.
- Statistics: `device-vertices` (draws), `device-vertices-run` (vertices),
  `vertices-on-cpu` (went back) and `accel-declined-vertices-<reason>`.
- In tests it is off unless `EMU_DRAW_VERTICES` is set or a test asks for it.

### Memory that vertices load from

A program may load from an address that differs between vertices, for example a table of
bones. `crates/shader/src/ranges.rs` follows the instructions that such an address depends on,
with the limits of the vertex number, the instance and the attributes of this draw, and gives
the lowest and highest address of every load. The CPU reads these windows
(`vertices-window-bytes`, phase `vertex-windows`), and the program finds its words in one more
constant buffer. The windows of a draw have at most 64 KiB together (`window-size`).

- An address that depends on a loaded value, or on an operation that is not modelled, has no
  limits. The pair of programs then stays on the CPU, named `range-<reason>`.
- The result of such an analysis is kept with every value it asked for. A later draw that gives
  the same answers takes it over (`vertex-windows-known`). A program for which
  fewer than a quarter of 256 draws were known stops this: many draws load from a new address
  each time. The gain on a phone is not measured.
- The windows belong to the inputs of the draw, so the checks for feedback cover them.
- The reference refuses a load from a misaligned address. The device does not notice one.
- Tests: 120,000 random instructions never gave a value outside its range. In
  `vertices_load_from_addresses_of_their_own` the software device and the reference agree.
  Which programs of the game qualify is not known before a phone report.

### Kept meshes

`meshes.rs` keeps the index list of a draw and the table of attribute words for each vertex
it uses, for as long as the guest memory behind them is unchanged. Change is told by the
stamps of `emulator_memory::Watch`; a prepared write over the range also counts. The ranges
still count as inputs of the draw, for the check of draws that read what they write. There
are two generations of at most 64 MiB each. What the newer one did not use is dropped when
it is full. `mesh-kept` and `vertices-kept` count what was used again. Strict mode and the
reference tests read everything each time.

## Headless submission replay

The CLI feature `replay-submit` implies `no-pixels`. After 700 completed display
callbacks it selects the first successful submission with at least 3,000 draw
launches. The caller keeps the original prepared batch. Seven additional
preparations run synchronously with the same input methods, memory, channel
state and GPU time. They must agree on counts, ordered write ranges and
syncpoint increments. A refusal, skipped draw, difference or timeout is
reported separately. No trial commits. Only aggregate timings leave the
process. The trial warms caches and adds wall time to the containing interval,
so compare this metric separately from a normal run.

This measures one large submission. It does not prove that the scene is the
one seen on the phone or that the submission accounts for an entire picture.
The normal APK does not enable the feature.

## Vertices on the CPU

Stream-out captures, and draws that do not qualify for the device, run their vertex program
on the CPU, in groups of up to `LANES` vertices (`batch.rs`).

- A load from a constant bank at an offset that differs between vertices, as a table of bone
  matrices needs, and the loads and stores of attributes work on a whole group at once.
- `words.rs` keeps the constants a launch has read in flat pages by bank and offset. A word
  is asked for once. A failed read is not remembered, so it fails again for its next reader.
- Exports leave a group in the order of their addresses, and finished vertices are found by
  number without a search when their numbers are dense.
- An incomplete last group also runs together. If a group cannot, its vertices run one by one
  and `vertices-alone-<reason>` counts it.
- The one-at-a-time interpreter stays the reference. Random programs compare the two.

## Repeated stream-out captures

For a matching vertex program, first vertex, instance and count, the renderer
replays the ordered list of distinct input requests. It checks actual bytes,
including prepared writes, and pins them again. A cache hit needs no new maps
of constants, attributes or byte ranges. On a miss the interpreter receives
the verified prefix and the first differing value, so those reads are charged
once. A failed read prevents caching that attempt. The `capture-lookup` timer
is part of `capture-points` and includes verification of the inputs.

A capture that has to run uses several threads. The calling thread runs the first
batch, which finds the constant banks and attributes that the rest needs. The
others run with a copy of those. Afterwards the calling thread reads and records
every word that they used, in an order in which one of them asked for it, and
compares the values. So pins, budgets and the record stay those of a capture on
one thread. If a word differs (`captured-shared-differs`), or a thread needs
anything that was not copied (`captured-shared-failed`), the calling thread runs
the vertices itself. Programs that load from global memory always run there.

## Values that are not varyings or constants

- Loads from global memory. `reach.rs` runs them with the constants of the draw,
  through any chain of pointers, and the program reads the results from one more
  constant buffer (`global-constants`). An address that differs between pixels
  is refused (`load-address`), as is memory that cannot be read (`load-memory`).
  Sums of two words with a carry between them are translated if nothing but
  integer sums sets the condition codes of the program.
- A varying that the vertex program does not write. If the constants alone do not
  rule out that a pixel reads it, a variant of the program marks a word when one
  does (`varying-marked`), with the same consequences as for a texture. The
  reference refuses a draw only if a visible pixel reads such a varying.

## Arithmetic

- Sums, differences and products are translated with `NoContraction`: a host that
  fuses a product and a sum gets other last bits than the guest's program.
- Sine and cosine are computed by a polynomial after an exact reduction. Vulkan
  only asks for 2^-11 between minus and plus half a turn, which is not enough for
  noise that a program makes from the last digits of a sine.
- A register of a neighbour in the quad that only takes part in differences is
  the own value plus or minus a fine derivative. Any other use needs the quad
  operations of Vulkan 1.1.

- `IADD3` takes halves of its operands and a shift of its first sum. Its flag and carry
  forms are refused and counted as `iadd3-flags`, `iadd3-carry` and `iadd3-other`.

## Viewport swizzles

Only the usual swizzle (X, Y, Z, W) is drawn. Zero would make every component X and leave all
triangles without area. Experimental mode takes it for a swizzle that was never set and counts
`assumed-swizzle-unset`. Others are refused.

A vertex program may have outputs besides a position and varyings (0.28.85). Declared clip distances
are ignored if `0x1510` turns them off. If it turns them on, or never was written, the draw is made
without clipping (`assumed-unclipped`). Position components or a layer that some path leaves
unwritten are 0, and W is 1 (`assumed-position-default`, `assumed-layer-default`). A layer or position
component that the header does not declare is dropped (`assumed-undeclared-dropped`). Outside of
experimental mode all of these refuse the draw, except for distances that are off.

Macros that read a register nobody wrote, and the replay of shadowed registers, give the reset
value: the usual swizzle and a far depth of one for all 16 viewports, zero for the rest. A
swizzle of zero that still reaches the renderer is counted as `swizzle-zero-replayed` or
`swizzle-zero-sent`, which tells where it came from.

## Streams that advance with the instances

In experimental mode all vertices of an instance can read one element of a stream: the first
instance plus the number of instances since then divided by the divisor of the stream. With a
divisor of zero all instances share the first element (`assumed-instances-share`). The renderer
reads such a stream like one with a stride of zero that starts at the element, so the
reference path, vertex tables and the device need nothing else. Every instance has its own table.

If a vertex program read such a stream, an empty instance says nothing about the next ones, and
none are skipped ahead. Draws without layers from the vertex program are still refused
(`unlayered-instanced-stream`).

## Banks with more bytes than there are

In experimental mode a constant bank may be bound with a size that ends outside the mapped
memory. The device gets the bytes up to the first gap and zeros after it
(`bank-partly-mapped`). The reference path reads word by word and refuses a word that is
not mapped.

## Writes of the zero register to attributes

`AST` from the zero register writes zero to every component, `ALD` into it drops what it loads. The
register after it is not register 256, so the count does not make such a transfer too long
(`maxwell::lane`). Transfers that are refused are named after what they use, such as
`attribute-indexed` or `attribute-of-vertex`.

## Conservative rasterization

Every pixel whose square a triangle touches is drawn, on the CPU. If a corner is behind the viewer,
the depth planes cut the triangle first and the pixels that touch the rest are drawn. Attributes
are taken at pixel centres and can be extrapolated. A centre where 1/W is not positive is refused;
experimental mode goes on with the same planes and notes `assumed-extrapolated-w`.

## What else is eligible

Triangles that cross a depth plane. The device clips them itself if the visible
range is zero to one and nothing moves the depth. Otherwise the CPU cuts them, and
also splits them where a depth is clamped, because the depth is only linear on
each side. A perspective triangle clamped at the farthest depth is refused
(`depth-limit`) if the comparison tells equal from nearer: a device may round the
division.

At least 64 estimated pixels, at most 65,536 triangles (the limit of a launch), 16
textures, 12 constant banks and 15 varyings.

## Self-check

Always on in strict mode and in tests. In the app's experimental mode it is off
unless the setting "Check the graphics chip (slow)" is on (0.28.74): a program that
rounds differently would otherwise run on the CPU for the rest of the session.
Without it, nothing finds a program that the device really gets wrong.

Draws 0, 4, 40 and 400 of each program also run on the CPU. A pixel is wrong if
a channel differs by more than 0.02. Some programs store two 12-bit numbers in
the three color bytes of an RGBA8 pixel, where one step of the first number is 16
steps of the middle byte. Pixels with equal alpha whose numbers are both at most
16 of 4,096 steps apart are therefore right, and counted as `-packed-N`. More than 16 + 2% of the changed pixels
wrong rejects the program for the session, and the CPU result is kept. Other
draws of a program are not compared.

## Draws left out

Only in the app's experimental mode. Results held in memory are charged against a
limit. A result that is only on the device is charged once per image, not once
per draw, and not at all after a newer one replaces it. Something that still
does not fit is left out, and the submission goes on, so its end is always
signalled and the program does not wait for ever. Each case is counted by name:
`without-half-of-draws`, `without-rest-of-draws`, `without-method`,
`without-any-draw`. Strict mode refuses the submission as before.

A method that is refused before it changes anything is skipped in place, as
`method-<offset>-<reason>`. Preparation goes on with the next one. Other refusals
still prepare the submission again without the method or draw. A refused BEGIN takes
its draws with it, up to the next one, as one skip.

One submission may write 262,144 separate ranges. From 4,096 on, ranges that touch are
merged first and `many-write-ranges` counts it. A submission that is complete but cannot be
published is named `SubmitOverlapsReply`, `SubmitWriteRanges` or `SubmitOtherSyncpoint`.

If a submission is refused as a whole, only its host methods (below `0x100`: semaphores and
syncpoints) are carried out, so that the program does not wait for ever.

Nothing is collected about a skipped draw except its name. The detailed census runs
only where a submission ends with the refusal. In build 118 it took most of the 12.5 s per
picture in a scene with about 4,370 skipped draws.

The override of the render condition (`0x1944`) is carried out: 0 uses the condition, 1
always draws, 2 never does. Any other value refuses the draw. The switches for geometry
counters (`0xd68`) do not change pixels. Reports of those counters are still refused.

## Triangle strips

Indexed strips, packed or between BEGIN and END (experimental mode only), become the list of
their triangles when the indices are read. Every other triangle is turned, so that culling
sees the same side. Everything after that treats them as a list. A strip has at most 65,536
triangles. Primitive restart is refused. Tests: `strips_draw_like_lists` and the index test
in `draw.rs`.

Without indices, strips and lists of more than two triangles take the same way with the
numbers of their vertices as the indices (`arrays_draw_like_index_lists`). The list is kept
like one that was read.

## Textures that are not there

Only in experimental mode, where handle zero with an empty descriptor counts as no
texture. The device binds one texel that reads zero in every channel, like the
reference path (`texture-null` counts these).

## Clears and images to use again

A clear of a whole image is a Vulkan clear command if its value stores exactly
the same bits: normalized numbers, zero and normal positive floats, sRGB only with
colors of 0 or 255, 24-bit depths only at either end. Everything else copies a
tile with the bits. Images that are let go of are kept for new ones of the same
shape, up to 256 images and 512 MiB. What is beyond that is destroyed when the
commands that used it are done, without waiting for the device.

## Pipeline cache

The app keeps compiled pipelines in its cache directory between runs. The file
has its own header with size and checksum; a damaged file, or one that the
driver does not know, is ignored. It is replaced as a whole.

## Phone log

The `device='...'` field lists accelerated draws, `accel-declined-<reason>`,
`accel-refused-<reason>` (`-L` is the line in `draw_device.cpp`, `-F` the number of the
format in `HostFormat`), `accel-check-good|bad-...` and the time of each phase
(`accel-load`, `accel-device`, `accel-check`, `accel-store`). The Settings
switch "Draw on the graphics chip" turns the device off.

`fragment-setup` has parts of its own: `setup-raster` is everything before the device is
asked, `setup-offer` the request. `setup-constants` and `setup-textures` lie inside the
request, and `device-vertices` does too.

`shade-<reason>` in the phase times is CPU shading, split by why the draw was
not offered to the device: `unsupported`, `depth-test`, `depth-target`,
`stores`, `targets` (a second target), `masked`, `clipped`, `small`, `nothing`,
or `on-cpu` for no recorded reason. Until 0.28.58 the four reasons from `stores`
to `clipped` were one, `stores-or-targets`.

## Light survey

A pass that turns light into black cannot be found by looking at the last picture only. In
experimental mode the phone therefore surveys one submission every 120 seconds, if the one before
it had at least 300 draws (`crates/gpu/src/survey.rs`). Before and after a draw it reads the
images back and logs one line: program, region, share of corners whose attributes are not zero, for
every target the changed share and how much of the region is lit, and the light of every input.

- It changes no result and keeps no pixels, only counts, means and maxima. A test compares a scene
  with and without it.
- It stops after 220 lines or 12 seconds. Objects, which are draws of a vertex program that write
  depths, get a third of both, so that the passes that light them always get their lines. Until
  0.28.85 passes over less than half of a target shared the part of the objects. With a picture of
  832x464 in targets of 1920x1080 those were all of them.
  Draws below 1/64 of their target are left out. The same program on the same target is listed
  again only if it covers four times as much.
- A line also has the depth and stencil tests and what the depth image holds.
- Some draws also run on the CPU for a part of their region (0.28.84), as `exact <draw>`: 4 rows of
  passes over the picture, and the middle of at most 6 objects that changed nothing. The line tells
  how many pixels passed, how many of the device's are wrong, the light before, as it should be and
  as it is, and for a few pixels how each color came about, with zeros and infinities followed back
  to what they were read from (`crates/shader/src/why.rs`). This takes at most about 6 more
  seconds and never rejects a program.
- `launch after=<draw>` tells how many words of a compute launch are not zero, or why it failed.
  `declined after=<draw>` names a draw that the device is not asked for.
- Light below 0.001 is written with an exponent, as in `4.0e-4`, because it is not none.
- `changed=0%` can mean that a pass repeated what was there. `region(…)` tells what is there now.
- The picture that is surveyed takes up to about 18 seconds longer. The log keeps the last survey.

## Physical evidence

Realme GT 7 Dream Edition (Immortalis-G720), 0.28.56-dev, 2026-12-29: 6,258
draws of about 942,000 ran on the device by frame 314. Every listed self-check
was good and no refusal was seen; the list in the log is cut at 1,200
characters, so later entries were not visible. Frames 285-306 took about
1,050 ms each. Device draws were about 148 ms of that (36 draws), CPU shading
about 343 ms.

The same phone, 0.28.64-dev, 2026-12-30: about 3,829 draws and 1.3 s per frame at
the end of 988 frames, 0 rejections. About 194 of the draws per frame ran on the device,
each with its own wait. Program `p1` still fails its self-check (1,518 of 4,096
pixels) and stays on the CPU.

The same phone, 0.28.65-dev, 2026-12-30: the same scene at 3,829 draws took about
432 ms per frame, 337 ms of it `prepare-submit`, with 0 rejections. Largest parts
per frame: vertex work of triangles about 110 ms, accelerating draws 58 ms,
fetching images back 44 ms, fragment setup 38 ms, constant reads 38 ms, texel
reads 29 ms, waiting for the device 29 ms.

The same phone, 0.28.73-dev, 2027-01-02, interpreter: about 269 ms per picture in
a light scene and 10 to 11 s in a 3D scene with about 1,430 draws, 0 rejections.
In the 3D scene two programs with packed numbers (1 to 5 steps of 4,096 apart) and
`p1` had failed the self-check, which left about 173 draws per picture to the
CPU. In the light scene a clear took about 0.64 ms and a copy about 0.87 ms. Only
24 unused images were kept then, and every one beyond that waited for the whole
device. 0.28.74 changes both; its effect on the phone is not measured yet.

## Next

Presenting images without a copy, small draws and vertex programs. Until those move, the CPU still does most of the
work of a frame.

## Refusals by the device

`accel-refused-device-limit-L842` names the line of the check in
`native/gpu-lab/src/draw_device.cpp` of the same version. Without a line it was
the count of targets in `crates/android-ffi/src/draw_device.rs`.
