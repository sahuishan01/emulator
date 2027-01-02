#pragma once
#include <cstddef>
#include <cstdint>
// Mirrors crates/android-ffi/src/draw_device.rs.
struct DrawTexture {
    // Names the texels.
    uint64_t key;
    const uint8_t* const* texels;
    // Of each level, or the image that is each level of each layer if `resident` is set.
    const uint64_t* lengths;
    uint32_t format, width, height, layers, levels, kind; // One image, an array, a volume with slices for layers, or a cube with faces.
    uint32_t swizzle[4];
    uint32_t wrap[3];
    uint32_t linear, linear_mips;
    float lod[2];
    uint32_t resident;
    uint32_t reduction;
};
struct DrawBank { const uint8_t* bytes; uint64_t length; };
struct DrawStorage {
    const uint64_t* layers;
    uint32_t layer_count;
    uint32_t size[2];
    uint32_t reserved;
};
enum DrawOperation : uint32_t {
    kDraw = 0,   // Draw to the target. Finishes later.
    kUpload = 1, // Replace the region of the target with `pixels`.
    kRead = 2,   // Wait, then copy the region of the target to `pixels`.
    kRetire = 3, // Only release what `retired` names.
    kFill = 5,   // Replace every pixel of the region with the one in `pixels`.
    kMarks = 4,  // Wait, then move the 256 marks to `pixels` and clear them.
    kPassed = 6, // Wait, then move the samples counted so far to `passed`.
    kForget = 7, // Drop them instead, without waiting.
    kCopy = 8,   // Replace the region with that of the one image in `others`, of the same format and size.
};
struct DrawRequest {
    uint64_t program;
    const uint32_t* vertex_code;
    const uint32_t* fragment_code;
    const float* vertices;
    const DrawBank* banks;
    const DrawTexture* textures;
    const uint64_t* retired;
    uint8_t* pixels;
    uint64_t pixels_length;
    // Created with the format and size by its first use. Zero for a draw that
    // only has a depth attachment.
    uint64_t target;
    // Targets of the same size for the colour outputs after the first.
    const uint64_t* others;
    // Multi-layer storage targets written by fragment storage instructions.
    const DrawStorage* storage;
    uint32_t vertex_words, fragment_words, vertex_count, varyings;
    uint32_t bank_count, texture_count, retired_count, format;
    uint32_t size[2], region[4], scissor[4];
    // Of each colour output, zero without blending. Otherwise 0x100 and the
    // colour source, colour destination, alpha source and alpha destination
    // from the lowest bits up: zero, one, source alpha or its inverse.
    uint32_t blends[4];
    uint32_t other_formats[3], load, count;
    uint32_t operation, other_count;
    // The depth attachment or zero, at least as large as the target. The
    // function counts from never, less, equal, ... to always.
    uint64_t depth;
    uint32_t depth_format, depth_function, depth_write, depth_size[2];
    // The stencil test, which needs a depth attachment with stencils. What to
    // do if it fails, if only the depth test fails, and if both pass, in the
    // order of VkStencilOp. The function is one of those of the depth.
    uint32_t stencil, stencil_operations[3], stencil_function, stencil_reference, stencil_compare_mask, stencil_write_mask;
    uint32_t storage_count;
    // The fragment program writes to the buffer for marks: set 2, binding 4.
    uint32_t marks;
    // Only if `raw` is set. Three a triangle, each below `vertex_count`.
    const uint32_t* indices;
    uint32_t index_count;
    // Zero if the vertex program passes its attributes on. Otherwise it is a
    // translated one: every attribute is four words of any type, `varyings`
    // counts the attributes after the first, this is one more than the vectors
    // it hands to the fragment program, and it may read the constant banks.
    uint32_t raw;
    // Sides to leave out, 1 for the front and 2 for the back, and whether
    // corners in clockwise order as seen show the front.
    uint32_t cull, clockwise;
    // Draw depths beyond zero and one as the nearer of the two. Without it
    // nothing is drawn there.
    uint32_t clamp;
    // How many of the last textures the vertex program reads, which needs
    // `raw`. The fragment program reads the others.
    uint32_t vertex_textures;
    // Samples of every draw with `count` set. Only `kPassed` returns them.
    uint64_t passed;
};
static_assert(sizeof(void*) != 8 || (sizeof(DrawTexture) == 104 && sizeof(DrawStorage) == 24 && sizeof(DrawRequest) == 328 && offsetof(DrawRequest, passed) == 320));
// 0 done, 1 device error, 2 beyond a limit, 3 unsupported format, 4
// refused program, 5 no such sampling of depths. Only 1 changes anything: the contents of every target are
// lost. The device is created by the first call and belongs to the calling thread.
extern "C" uint32_t emulator_draw_device_run(DrawRequest* request);
void draw_device_close();
// Where the driver's compiled pipelines are kept between runs. Takes effect
// with the next device; an empty path keeps nothing. Same thread as above.
void draw_device_cache_file(const char* path);
extern "C" uint32_t emulator_program_set_draw_callback_v1(uint32_t (*callback)(DrawRequest*));
