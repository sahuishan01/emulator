// Host test harness: serve the Vulkan backend of the app over standard input
// and output. The other side is the test device in crates/gpu/src/accel.rs.
// Test tooling only.
//
// c++ -std=c++17 -O1 -I native/gpu-lab/src tools/draw-run/draw_run.cpp
//     native/gpu-lab/src/draw_device.cpp -lvulkan -o /tmp/draw_run
#include "draw_device.h"
#include <cstdio>
#include <cstdlib>
#include <deque>
#include <unistd.h>
#include <vector>
static void take(void* out, size_t n) { if (std::fread(out, 1, n, stdin) != n) std::exit(3); }
static uint32_t word() { uint32_t v; take(&v, 4); return v; }
template <class T> static std::vector<T> list(uint32_t n) { std::vector<T> v(n); if (n) take(v.data(), n * sizeof(T)); return v; }
int main() {
    // Validation layers print to standard output.
    std::FILE* const result = fdopen(dup(1), "wb");
    dup2(2, 1);
    for (;;) {
        uint32_t operation;
        if (std::fread(&operation, 4, 1, stdin) != 1) break;
        DrawRequest r{};
        r.operation = operation;
        const auto retired = list<uint64_t>(r.retired_count = word());
        r.retired = retired.data();
        take(&r.target, 8);
        r.format = word();
        take(r.size, 8); take(r.region, 16);
        std::vector<uint32_t> vertex, fragment;
        std::vector<uint64_t> others;
        std::vector<float> vertices;
        std::vector<uint32_t> indices;
        std::deque<std::vector<uint8_t>> bytes;
        std::vector<DrawBank> banks;
        std::deque<std::vector<const uint8_t*>> levels;
        std::deque<std::vector<uint64_t>> lengths;
        std::vector<DrawTexture> textures;
        std::deque<std::vector<uint64_t>> storage_layers;
        std::vector<DrawStorage> storage;
        std::vector<uint8_t> pixels;
        if (operation == kDraw) {
            take(&r.program, 8);
            vertex = list<uint32_t>(r.vertex_words = word());
            fragment = list<uint32_t>(r.fragment_words = word());
            r.varyings = word();
            vertices = list<float>(word());
            r.vertex_count = uint32_t(vertices.size()) / 4 / (r.varyings + 1);
            r.raw = word(); r.cull = word(); r.clockwise = word(); r.clamp = word(); r.vertex_textures = word();
            indices = list<uint32_t>(r.index_count = word());
            // The image of the header only has the size of the draw.
            r.target = 0;
            for (uint32_t i = 0, n = word(); i < n; ++i) {
                uint64_t id; uint32_t size[2];
                take(&id, 8); const uint32_t format = word(); take(size, 8);
                if (!i) { r.target = id; r.format = format; continue; }
                if (i > 3) std::exit(3);
                others.push_back(id); r.other_formats[i - 1] = format;
            }
            r.others = others.data(); r.other_count = uint32_t(others.size());
            if (word()) {
                take(&r.depth, 8); r.depth_format = word(); take(r.depth_size, 8);
                r.depth_function = word(); r.depth_write = word();
                r.stencil = word(); take(r.stencil_operations, 7 * 4);
            }
            take(r.scissor, 16);
            take(r.blends, 16); r.load = word(); r.count = word(); r.marks = word();
            r.bank_count = word(); r.texture_count = word(); r.storage_count = word();
            for (uint32_t i = 0; i < r.bank_count; ++i) { bytes.push_back(list<uint8_t>(word())); banks.push_back({bytes.back().data(), bytes.back().size()}); }
            textures.resize(r.texture_count);
            for (auto& t : textures) {
                take(&t.key, 8);
                take(&t.format, 19 * 4); // Every field from the format to `reduction`.
                auto& at = levels.emplace_back(); auto& size = lengths.emplace_back();
                if (t.resident) size = list<uint64_t>(t.layers * t.levels);
                for (uint32_t n = t.resident ? 0 : (t.kind >= 2 ? 1 : t.layers) * t.levels; n; --n) { bytes.push_back(list<uint8_t>(word())); at.push_back(bytes.back().data()); size.push_back(bytes.back().size()); }
                t.texels = at.data(); t.lengths = size.data();
            }
            storage.resize(r.storage_count);
            for (auto& s : storage) {
                s.layer_count = word(); take(s.size, 8);
                storage_layers.push_back(list<uint64_t>(s.layer_count));
                s.layers = storage_layers.back().data();
            }
        } else if (operation == kCopy) {
            others = list<uint64_t>(r.other_count = 1);
            r.others = others.data();
        } else {
            pixels.resize(word());
            if ((operation == kUpload || operation == kFill) && !pixels.empty()) take(pixels.data(), pixels.size());
            if (operation == kFill) {
                const uint32_t mask = word();
                r.depth_write = (mask & 0xffffff) != 0; r.stencil = mask >> 24 != 0;
            }
        }
        r.vertex_code = vertex.data(); r.fragment_code = fragment.data(); r.vertices = vertices.data();
        r.indices = indices.data();
        r.banks = banks.data(); r.textures = textures.data(); r.storage = storage.data();
        r.pixels = pixels.data(); r.pixels_length = pixels.size();
        static const char* const kept = std::getenv("EMU_DRAW_CACHE");
        if (kept) draw_device_cache_file(kept);
        const uint32_t code = emulator_draw_device_run(&r);
        // Nothing passed in may be used after the call.
        for (auto& b : bytes) std::fill(b.begin(), b.end(), uint8_t{0xa5});
        std::fill(vertices.begin(), vertices.end(), -7.f);
        std::fill(indices.begin(), indices.end(), ~0u);
        std::fwrite(&code, 4, 1, result); std::fwrite(&r.passed, 8, 1, result);
        if (operation == kRead || operation == kMarks) std::fwrite(pixels.data(), 1, pixels.size(), result);
        std::fflush(result);
    }
    std::fclose(result);
    draw_device_close();
}
