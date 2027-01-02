// Runs collected guest draws on a Vulkan device of its own. Drawn images stay
// on the device; draws are recorded into a few command buffers in flight and
// only a read or a request for the sample count waits for them. After an error the
// device starts over, and the caller repeats its work on the reference path.
#include "draw_device.h"
#include <vulkan/vulkan.h>
#include <algorithm>
#include <array>
#include <cmath>
#include <cstdio>
#include <cstring>
#include <deque>
#include <functional>
#include <map>
#include <memory>
#include <numeric>
#include <stdexcept>
#include <string>
#include <type_traits>
#include <utility>
#include <vector>
#if defined(__ANDROID__)
#include <android/log.h>
#define DRAW_LOGE(...) __android_log_print(ANDROID_LOG_ERROR, "EmulatorDraw", __VA_ARGS__)
#define DRAW_LOGI(...) __android_log_print(ANDROID_LOG_INFO, "EmulatorDraw", __VA_ARGS__)
#else
#define DRAW_LOGE(...) (std::fprintf(stderr, __VA_ARGS__), std::fputc('\n', stderr))
#define DRAW_LOGI(...) ((void)0)
#endif

namespace {
std::string cache_file;
// The driver checks that a cache is its own, not that the file is whole.
struct CacheHead { char magic[8]; uint64_t size, sum; };
constexpr char kCacheMagic[8]{'E', 'M', 'U', 'P', 'I', 'P', 'E', '1'};
constexpr uint64_t kMaxCache = 256u << 20;
uint64_t sum_of(const std::vector<char>& data) {
    uint64_t h = 0xcbf29ce484222325u;
    for (const char c : data) h = (h ^ uint8_t(c)) * 0x100000001b3u;
    return h;
}
std::vector<char> load_cache() {
    std::vector<char> data;
    std::FILE* f = cache_file.empty() ? nullptr : std::fopen(cache_file.c_str(), "rb");
    if (!f) return data;
    CacheHead head{};
    if (std::fread(&head, sizeof(head), 1, f) == 1 && std::memcmp(head.magic, kCacheMagic, 8) == 0 && head.size <= kMaxCache) {
        data.resize(size_t(head.size));
        if (std::fread(data.data(), 1, data.size(), f) != data.size() || sum_of(data) != head.sum) data.clear();
    }
    std::fclose(f);
    return data;
}
void store_cache(const std::vector<char>& data) {
    const std::string part = cache_file + ".part";
    std::FILE* f = std::fopen(part.c_str(), "wb");
    if (!f) return;
    CacheHead head{};
    std::memcpy(head.magic, kCacheMagic, 8);
    head.size = data.size(); head.sum = sum_of(data);
    bool good = std::fwrite(&head, sizeof(head), 1, f) == 1 && std::fwrite(data.data(), 1, data.size(), f) == data.size();
    good = std::fclose(f) == 0 && good;
    if (!good || std::rename(part.c_str(), cache_file.c_str()) != 0) std::remove(part.c_str());
}
constexpr uint32_t kBankBytes = 65536;
constexpr uint32_t kFrames = 3;
// As in crates/shader/src/translate.rs.
constexpr uint32_t kMarkBinding = 4;
constexpr VkDeviceSize kMarkBytes = 256 * 4;
// Submitted early, so that the device works while more is recorded.
constexpr uint32_t kFrameDraws = 64;
constexpr VkDeviceSize kArenaBytes = 24u << 20;
constexpr uint32_t kFrameSets = 3 * kFrameDraws;
// A picture retires many images and soon needs as many of the same shapes.
constexpr size_t kSpareTargets = 256;
constexpr VkDeviceSize kSpareBytes = 512u << 20;
constexpr size_t kJoined = 1024;
constexpr size_t kStacks = 8;
constexpr uint32_t kOutputs = 4; // Every device has that many.
// The targets of a draw and then its depth; zero where there is none.
using Outputs = std::array<uint64_t, kOutputs + 1>;
enum Refusal : uint32_t { kError = 1, kLimit = 2, kFormat = 3, kProgram = 4, kDepthFilter = 5 };
// The line that refused goes above the code, to name it in reports, and one
// more than the format above that if there is one.
struct Refused {
    uint32_t code;
    constexpr Refused(Refusal why, uint32_t line = __builtin_LINE()) : code(why | (line & 0xffff) << 8) {}
    static constexpr Refused format(uint32_t which, uint32_t line = __builtin_LINE()) {
        Refused out(kFormat, line);
        out.code |= (std::min(which, 253u) + 1) << 24;
        return out;
    }
};

void check(VkResult result, const char* what) {
    if (result != VK_SUCCESS) throw std::runtime_error(std::string(what) + ": " + std::to_string(result));
}
template <class T> T info(VkStructureType type) { T out{}; out.sType = type; return out; }
struct Format { VkFormat vk; uint32_t bytes; };
// In the order of emulator_gpu::HostFormat.
constexpr std::array<Format, 15> kFormats{{
    {VK_FORMAT_R8_UNORM, 1}, {VK_FORMAT_R8G8_UNORM, 2}, {VK_FORMAT_R8G8B8A8_UNORM, 4},
    {VK_FORMAT_R8G8B8A8_SRGB, 4}, {VK_FORMAT_B8G8R8A8_UNORM, 4}, {VK_FORMAT_A2B10G10R10_UNORM_PACK32, 4},
    {VK_FORMAT_B10G11R11_UFLOAT_PACK32, 4}, {VK_FORMAT_R16_SFLOAT, 2}, {VK_FORMAT_R16G16_SFLOAT, 4},
    {VK_FORMAT_R16G16B16A16_SFLOAT, 8}, {VK_FORMAT_R32_SFLOAT, 4}, {VK_FORMAT_R32G32_SFLOAT, 8},
    {VK_FORMAT_R32G32B32A32_SFLOAT, 16}, {VK_FORMAT_D24_UNORM_S8_UINT, 4}, {VK_FORMAT_D32_SFLOAT, 4},
}};
// Blend factors one, zero, one, zero: the source replaces the target.
constexpr uint32_t kReplace = 0x0101;
// Rows are words with the depth in the low 24 bits and the stencil above.
constexpr uint32_t kPacked = 13;
constexpr uint32_t kBytes = 0;
constexpr bool is_depth(uint32_t format) { return format >= kPacked; }
// What a program samples of an image, which is never a stencil.
constexpr VkImageAspectFlags sampled(uint32_t format) { return is_depth(format) ? VK_IMAGE_ASPECT_DEPTH_BIT : VK_IMAGE_ASPECT_COLOR_BIT; }
constexpr VkImageAspectFlags aspect(uint32_t format) { return format == kPacked ? VK_IMAGE_ASPECT_DEPTH_BIT | VK_IMAGE_ASPECT_STENCIL_BIT : is_depth(format) ? VK_IMAGE_ASPECT_DEPTH_BIT : VK_IMAGE_ASPECT_COLOR_BIT; }
constexpr VkImageLayout attached(uint32_t format) {
    return is_depth(format) ? VK_IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL : VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL;
}
uint32_t colors(const DrawRequest& r) { return r.target ? r.other_count + 1 : 0; }
// Of every colour output. The rest is zero, which is a format as well.
using Formats = std::array<uint32_t, kOutputs>;
Formats formats(const DrawRequest& r) {
    Formats out{};
    for (uint32_t i = 0; i < colors(r); ++i) out[i] = i ? r.other_formats[i - 1] : r.format;
    return out;
}
// Zero without a depth attachment.
uint32_t depth_key(const DrawRequest& r) { return r.depth ? r.depth_format + 1 : 0; }
constexpr std::array<VkBlendFactor, 10> kFactors{{VK_BLEND_FACTOR_ZERO, VK_BLEND_FACTOR_ONE,
    VK_BLEND_FACTOR_SRC_ALPHA, VK_BLEND_FACTOR_ONE_MINUS_SRC_ALPHA,
    VK_BLEND_FACTOR_SRC_COLOR, VK_BLEND_FACTOR_ONE_MINUS_SRC_COLOR,
    VK_BLEND_FACTOR_DST_ALPHA, VK_BLEND_FACTOR_ONE_MINUS_DST_ALPHA,
    VK_BLEND_FACTOR_DST_COLOR, VK_BLEND_FACTOR_ONE_MINUS_DST_COLOR}};
constexpr std::array<VkComponentSwizzle, 6> kSwizzles{{VK_COMPONENT_SWIZZLE_ZERO, VK_COMPONENT_SWIZZLE_ONE,
    VK_COMPONENT_SWIZZLE_R, VK_COMPONENT_SWIZZLE_G, VK_COMPONENT_SWIZZLE_B, VK_COMPONENT_SWIZZLE_A}};
// The last three differ in the color of the border.
constexpr std::array<VkSamplerAddressMode, 6> kWraps{{VK_SAMPLER_ADDRESS_MODE_REPEAT,
    VK_SAMPLER_ADDRESS_MODE_MIRRORED_REPEAT, VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
    VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_BORDER, VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_BORDER, VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_BORDER}};

bool is_volume(const DrawTexture& t) { return t.kind == 2; }
bool is_cube(const DrawTexture& t) { return t.kind == 3; }
bool is_whole(const DrawTexture& t) { return is_volume(t) || is_cube(t); }
// Separate runs of texels: a level of a volume or a cube is a single one,
// but the slices of a volume can be images of their own.
uint32_t blobs(const DrawTexture& t) { return (is_whole(t) && !t.resident ? 1 : t.layers) * t.levels; }
using Key = std::array<uint32_t, 15 + 2 * kOutputs>;

struct Device {
    struct Buffer { VkBuffer buffer{}; VkDeviceMemory memory{}; uint8_t* map{}; VkDeviceSize size{}; };
    struct Image { VkImage image{}; VkDeviceMemory memory{}; VkImageView view{}; VkDeviceSize bytes = 0; };
    struct Target {
        Image image;
        VkFramebuffer framebuffer{}; // Of this target alone; none for depth.
        uint32_t format{}, width{}, height{};
        VkImageLayout layout = VK_IMAGE_LAYOUT_UNDEFINED;
        std::map<std::array<uint32_t, 5>, VkImageView> views;
        uint64_t version = 0; // Of the contents; never the same twice.
        bool early = false; // Vertices can read it, too.
    };
    // Copies of several targets as the layers and levels or the slices of one image.
    struct Stack {
        Image image;
        std::map<std::array<uint32_t, 5>, VkImageView> views;
        uint32_t format{}, width{}, height{}, levels{};
        bool volume = false;
        VkImageLayout layout = VK_IMAGE_LAYOUT_UNDEFINED;
        std::vector<uint64_t> ids, versions; // A retired one is zero. Every level of a layer, then the next layer.
        uint64_t used = 0;
        bool early = false;
    };
    struct Texture { Image image; std::map<std::array<uint32_t, 5>, VkImageView> views; bool early = false; };
    // Commands with everything they refer to until the fence signals.
    struct Frame {
        VkCommandBuffer cb{};
        VkFence fence{};
        VkDescriptorPool descriptors{};
        Buffer arena;
        VkDeviceSize used = 0;
        uint32_t draws = 0;
        uint64_t serial = 0;
        // Used in this frame, and those at the end that are still of interest.
        uint32_t queries = 0, counted = 0;
        bool recording = false, submitted = false;
    };
    // How many textures a program may have, by itself and with descriptors that
    // count against the larger limits of descriptor indexing.
    uint32_t few_textures = 0, many_textures = 0;
    struct Program {
        VkShaderModule vertex{}, fragment{};
        VkDescriptorSetLayout sets[3]{};
        VkPipelineLayout layout{};
        // Targets, depth format, function and write, the stencil test without
        // its reference value, then the formats and the blending of the targets.
        std::map<Key, VkPipeline> pipelines;
    };
    struct StorageArray {
        Image image;
        uint32_t format{}, width{}, height{}, layers{};
        VkImageLayout layout = VK_IMAGE_LAYOUT_UNDEFINED;
        bool early = false; // Never.
    };
    VkInstance instance{};
    VkPhysicalDevice physical{};
    VkDevice device{};
    VkQueue queue{};
    VkPhysicalDeviceProperties properties{};
    VkPhysicalDeviceMemoryProperties memory{};
    bool precise = false, clamps = false, independent = false, filter_minmax = false, minmax_swizzle = false, keeps_odd = false, quad_swap = false, storage_images = false, fragment_writes = false;
    VkCommandPool commands{};
    VkCommandBuffer cb{}; // Of the current frame, while it records.
    VkQueryPool query{};
    uint64_t passed = 0; // Samples in finished frames.
    VkPipelineCache cache{};
    // Pipelines made since the cache was last stored, and how many may be.
    uint32_t unsaved = 0, save_after = 32;
    std::array<Frame, kFrames> frames;
    uint32_t current = 0;
    Buffer readback;
    Buffer marks; // Zero wherever no program has set a word since the last look.
    // The render pass that is still open, if any.
    bool open_pass = false;
    Outputs open_target{};
    std::array<uint32_t, 4> open_region{};
    std::map<std::pair<Formats, std::array<uint32_t, 3>>, VkRenderPass> passes;
    // Of several targets, or with depth. Images serve one target after another,
    // so that the views say which they are.
    std::map<std::array<VkImageView, kOutputs + 1>, VkFramebuffer> joined;
    std::map<std::pair<uint32_t, uint32_t>, VkFramebuffer> empty_framebuffers;
    std::map<uint64_t, Target> targets;
    // Draws hold on to several while more are added, so they must not move.
    std::deque<StorageArray> storage_arrays;
    std::deque<Target> spare; // Of retired targets, oldest first.
    VkDeviceSize spare_bytes = 0;
    // Destroyed once the frame that was last when they went is done, so that
    // letting go of an image never waits for the device.
    std::deque<std::pair<uint64_t, std::function<void()>>> dead;
    uint64_t serial = 0;
    std::map<uint64_t, Program> programs;
    std::map<uint64_t, Texture> textures;
    std::vector<Stack> stacks;
    uint64_t clock = 0;
    std::map<std::array<uint32_t, 8>, VkSampler> samplers;

    Device() { try { open(); } catch (...) { close(); throw; } }
    ~Device() { close(); }
    Device(const Device&) = delete;
    Device& operator=(const Device&) = delete;

    void open() {
        auto app = info<VkApplicationInfo>(VK_STRUCTURE_TYPE_APPLICATION_INFO);
        app.apiVersion = VK_API_VERSION_1_1;
        auto ii = info<VkInstanceCreateInfo>(VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO);
        ii.pApplicationInfo = &app;
        check(vkCreateInstance(&ii, nullptr, &instance), "instance");
        uint32_t n = 0;
        check(vkEnumeratePhysicalDevices(instance, &n, nullptr), "devices");
        std::vector<VkPhysicalDevice> all(n);
        check(vkEnumeratePhysicalDevices(instance, &n, all.data()), "devices");
        uint32_t family = 0;
        for (auto candidate : all) {
            uint32_t count = 0;
            vkGetPhysicalDeviceQueueFamilyProperties(candidate, &count, nullptr);
            std::vector<VkQueueFamilyProperties> families(count);
            vkGetPhysicalDeviceQueueFamilyProperties(candidate, &count, families.data());
            for (uint32_t i = 0; i < count && !physical; ++i)
                if (families[i].queueFlags & VK_QUEUE_GRAPHICS_BIT) { physical = candidate; family = i; }
        }
        if (!physical) throw std::runtime_error("no graphics device");
        vkGetPhysicalDeviceProperties(physical, &properties);
        vkGetPhysicalDeviceMemoryProperties(physical, &memory);
        if (properties.limits.maxUniformBufferRange < kBankBytes) throw std::runtime_error("uniform range");
        VkPhysicalDeviceFeatures have{}, want{};
        vkGetPhysicalDeviceFeatures(physical, &have);
        precise = have.occlusionQueryPrecise;
        want.occlusionQueryPrecise = have.occlusionQueryPrecise;
        want.depthClamp = have.depthClamp;
        clamps = have.depthClamp;
        independent = have.independentBlend;
        want.independentBlend = have.independentBlend;
        want.fragmentStoresAndAtomics = have.fragmentStoresAndAtomics;
        fragment_writes = have.fragmentStoresAndAtomics;
        storage_images = fragment_writes &&
            supports(VK_FORMAT_R32_UINT, VK_FORMAT_FEATURE_STORAGE_IMAGE_BIT | VK_FORMAT_FEATURE_STORAGE_IMAGE_ATOMIC_BIT);
        // Guest offsets are bounded by the shader, but stay safe if possible.
        want.robustBufferAccess = have.robustBufferAccess;
        uint32_t ext_count = 0;
        check(vkEnumerateDeviceExtensionProperties(physical, nullptr, &ext_count, nullptr), "extensions");
        std::vector<VkExtensionProperties> exts(ext_count);
        check(vkEnumerateDeviceExtensionProperties(physical, nullptr, &ext_count, exts.data()), "extensions");
        std::vector<const char*> enabled_exts;
        bool indexing = false;
        for (const auto& e : exts) {
            if (std::strcmp(e.extensionName, VK_EXT_SAMPLER_FILTER_MINMAX_EXTENSION_NAME) == 0) {
                filter_minmax = true;
                enabled_exts.push_back(VK_EXT_SAMPLER_FILTER_MINMAX_EXTENSION_NAME);
            }
            if (std::strcmp(e.extensionName, VK_EXT_DESCRIPTOR_INDEXING_EXTENSION_NAME) == 0) indexing = true;
            if (std::strcmp(e.extensionName, VK_KHR_SHADER_FLOAT_CONTROLS_EXTENSION_NAME) == 0) keeps_odd = true;
        }
        auto subgroup_props = info<VkPhysicalDeviceSubgroupProperties>(
            VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SUBGROUP_PROPERTIES);
        auto props2 = info<VkPhysicalDeviceProperties2>(VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2);
        props2.pNext = &subgroup_props;
        auto minmax_props = info<VkPhysicalDeviceSamplerFilterMinmaxPropertiesEXT>(
            VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SAMPLER_FILTER_MINMAX_PROPERTIES_EXT);
        if (filter_minmax) {
            subgroup_props.pNext = &minmax_props;
        }
        auto floats = info<VkPhysicalDeviceFloatControlsPropertiesKHR>(
            VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FLOAT_CONTROLS_PROPERTIES_KHR);
        if (keeps_odd) { floats.pNext = props2.pNext; props2.pNext = &floats; }
        auto many = info<VkPhysicalDeviceDescriptorIndexingPropertiesEXT>(
            VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DESCRIPTOR_INDEXING_PROPERTIES_EXT);
        auto rebind = info<VkPhysicalDeviceDescriptorIndexingFeaturesEXT>(
            VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DESCRIPTOR_INDEXING_FEATURES_EXT);
        if (indexing) {
            many.pNext = props2.pNext; props2.pNext = &many;
            auto f2 = info<VkPhysicalDeviceFeatures2>(VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2);
            f2.pNext = &rebind;
            vkGetPhysicalDeviceFeatures2(physical, &f2);
            indexing = rebind.descriptorBindingSampledImageUpdateAfterBind != VK_FALSE;
            rebind = info<VkPhysicalDeviceDescriptorIndexingFeaturesEXT>(
                VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DESCRIPTOR_INDEXING_FEATURES_EXT);
            rebind.descriptorBindingSampledImageUpdateAfterBind = VK_TRUE;
        }
        vkGetPhysicalDeviceProperties2(physical, &props2);
        keeps_odd = keeps_odd && floats.shaderSignedZeroInfNanPreserveFloat32 != VK_FALSE;
        if (keeps_odd) enabled_exts.push_back(VK_KHR_SHADER_FLOAT_CONTROLS_EXTENSION_NAME);
        few_textures = std::min({32u, properties.limits.maxPerStageDescriptorSamplers, properties.limits.maxPerStageDescriptorSampledImages});
#ifdef DRAW_FEW_TEXTURES
        few_textures = 1; // Tests take the other way with every device.
#endif
        many_textures = few_textures;
        if (indexing) {
            enabled_exts.push_back(VK_EXT_DESCRIPTOR_INDEXING_EXTENSION_NAME);
            many_textures = std::max(few_textures, std::min({32u, many.maxPerStageDescriptorUpdateAfterBindSamplers,
                many.maxPerStageDescriptorUpdateAfterBindSampledImages}));
        }
        quad_swap = (subgroup_props.supportedStages & VK_SHADER_STAGE_FRAGMENT_BIT) != 0 &&
            (subgroup_props.supportedOperations & VK_SUBGROUP_FEATURE_QUAD_BIT) != 0;
        if (filter_minmax) {
            minmax_swizzle = minmax_props.filterMinmaxImageComponentMapping != VK_FALSE;
        }
        const float priority = 1;
        auto qi = info<VkDeviceQueueCreateInfo>(VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO);
        qi.queueFamilyIndex = family; qi.queueCount = 1; qi.pQueuePriorities = &priority;
        auto di = info<VkDeviceCreateInfo>(VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO);
        di.queueCreateInfoCount = 1; di.pQueueCreateInfos = &qi; di.pEnabledFeatures = &want;
        if (indexing) di.pNext = &rebind;
        di.enabledExtensionCount = uint32_t(enabled_exts.size());
        di.ppEnabledExtensionNames = enabled_exts.data();
        check(vkCreateDevice(physical, &di, nullptr, &device), "device");
        vkGetDeviceQueue(device, family, 0, &queue);
        auto ci = info<VkCommandPoolCreateInfo>(VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO);
        ci.flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT; ci.queueFamilyIndex = family;
        check(vkCreateCommandPool(device, &ci, nullptr, &commands), "command pool");
        for (auto& f : frames) {
            auto ai = info<VkCommandBufferAllocateInfo>(VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO);
            ai.commandPool = commands; ai.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY; ai.commandBufferCount = 1;
            check(vkAllocateCommandBuffers(device, &ai, &f.cb), "command buffer");
            auto fi = info<VkFenceCreateInfo>(VK_STRUCTURE_TYPE_FENCE_CREATE_INFO);
            check(vkCreateFence(device, &fi, nullptr, &f.fence), "fence");
            const VkDescriptorPoolSize sizes[]{{VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER, 16 * kFrameDraws},
                {VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, 32 * kFrameDraws},
                {VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, 4 * kFrameDraws}, {VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, kFrameDraws}};
            auto pi = info<VkDescriptorPoolCreateInfo>(VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO);
            if (indexing) pi.flags = VK_DESCRIPTOR_POOL_CREATE_UPDATE_AFTER_BIND_BIT_EXT;
            pi.maxSets = kFrameSets; pi.poolSizeCount = 4; pi.pPoolSizes = sizes;
            check(vkCreateDescriptorPool(device, &pi, nullptr, &f.descriptors), "descriptor pool");
        }
        auto oi = info<VkQueryPoolCreateInfo>(VK_STRUCTURE_TYPE_QUERY_POOL_CREATE_INFO);
        oi.queryType = VK_QUERY_TYPE_OCCLUSION; oi.queryCount = kFrames * kFrameDraws;
        check(vkCreateQueryPool(device, &oi, nullptr, &query), "query pool");
        auto pc = info<VkPipelineCacheCreateInfo>(VK_STRUCTURE_TYPE_PIPELINE_CACHE_CREATE_INFO);
        const auto kept = load_cache();
        pc.initialDataSize = kept.size(); pc.pInitialData = kept.empty() ? nullptr : kept.data();
        check(vkCreatePipelineCache(device, &pc, nullptr, &cache), "pipeline cache");
        DRAW_LOGI("Pipelines kept from earlier runs: %zu KiB", kept.size() / 1024);
        [[maybe_unused]] const VkFormatFeatureFlags depth_flags = VK_FORMAT_FEATURE_DEPTH_STENCIL_ATTACHMENT_BIT |
            VK_FORMAT_FEATURE_TRANSFER_SRC_BIT | VK_FORMAT_FEATURE_TRANSFER_DST_BIT;
        DRAW_LOGI("Guest draws use %s (x8d24=%d d24s8=%d d32s8=%d d32=%d minmax=%d/%d quad=%d geom=%d odd=%d textures=%u/%u)",
            properties.deviceName,
            supports(VK_FORMAT_X8_D24_UNORM_PACK32, depth_flags),
            supports(VK_FORMAT_D24_UNORM_S8_UINT, depth_flags),
            supports(VK_FORMAT_D32_SFLOAT_S8_UINT, depth_flags),
            supports(VK_FORMAT_D32_SFLOAT, depth_flags),
            filter_minmax, minmax_swizzle, quad_swap, have.geometryShader != VK_FALSE, keeps_odd, few_textures, many_textures);
    }
    void drop(Buffer& b) {
        vkDestroyBuffer(device, b.buffer, nullptr); vkFreeMemory(device, b.memory, nullptr); b = {};
    }
    void drop(Image& i) {
        vkDestroyImageView(device, i.view, nullptr); vkDestroyImage(device, i.image, nullptr);
        vkFreeMemory(device, i.memory, nullptr); i = {};
    }
    void drop(Target& t) {
        for (auto& v : t.views) vkDestroyImageView(device, v.second, nullptr);
        vkDestroyFramebuffer(device, t.framebuffer, nullptr); drop(t.image);
    }
    void drop(Texture& t) {
        for (auto& v : t.views) vkDestroyImageView(device, v.second, nullptr);
        drop(t.image);
    }
    void drop(Stack& s) {
        for (auto& v : s.views) vkDestroyImageView(device, v.second, nullptr);
        drop(s.image);
    }
    void drop(Program& p) {
        for (auto& v : p.pipelines) vkDestroyPipeline(device, v.second, nullptr);
        vkDestroyPipelineLayout(device, p.layout, nullptr);
        for (auto s : p.sets) vkDestroyDescriptorSetLayout(device, s, nullptr);
        vkDestroyShaderModule(device, p.vertex, nullptr); vkDestroyShaderModule(device, p.fragment, nullptr);
    }
    void bury(uint64_t done) {
        for (; !dead.empty() && dead.front().first <= done; dead.pop_front()) dead.front().second();
    }
    template <class T> void later(T&& object) {
        dead.emplace_back(serial, [this, gone = std::decay_t<T>(std::forward<T>(object))]() mutable { drop(gone); });
    }
    void later(VkFramebuffer f) { dead.emplace_back(serial, [this, f] { vkDestroyFramebuffer(device, f, nullptr); }); }
    void save_cache() {
        if (unsaved == 0 || cache_file.empty()) return;
        unsaved = 0;
        size_t size = 0;
        if (vkGetPipelineCacheData(device, cache, &size, nullptr) != VK_SUCCESS || size == 0 || size > kMaxCache) return;
        std::vector<char> data(size);
        if (vkGetPipelineCacheData(device, cache, &size, data.data()) != VK_SUCCESS) return;
        data.resize(size);
        store_cache(data);
    }
    void close() {
        if (device) {
            vkDeviceWaitIdle(device);
            bury(UINT64_MAX);
            if (cache) save_cache();
            drop(readback); drop(marks);
            for (auto& f : frames) {
                drop(f.arena);
                vkDestroyDescriptorPool(device, f.descriptors, nullptr);
                vkDestroyFence(device, f.fence, nullptr);
            }
            for (auto& f : joined) vkDestroyFramebuffer(device, f.second, nullptr);
            for (auto& f : empty_framebuffers) vkDestroyFramebuffer(device, f.second, nullptr);
            for (auto& t : targets) drop(t.second);
            for (auto& t : spare) drop(t);
            for (auto& t : textures) drop(t.second);
            for (auto& s : stacks) drop(s);
            for (auto& sa : storage_arrays) drop(sa.image);
            for (auto& p : programs) drop(p.second);
            for (auto& s : samplers) vkDestroySampler(device, s.second, nullptr);
            for (auto& p : passes) vkDestroyRenderPass(device, p.second, nullptr);
            vkDestroyPipelineCache(device, cache, nullptr);
            vkDestroyQueryPool(device, query, nullptr);
            vkDestroyCommandPool(device, commands, nullptr);
            vkDestroyDevice(device, nullptr);
        }
        if (instance) vkDestroyInstance(instance, nullptr);
        device = {}; instance = {};
    }

    VkDeviceMemory allocate(const VkMemoryRequirements& need, VkMemoryPropertyFlags required, VkMemoryPropertyFlags preferred) {
        for (auto flags : {required | preferred, required})
            for (uint32_t i = 0; i < memory.memoryTypeCount; ++i)
                if ((need.memoryTypeBits >> i & 1) && (memory.memoryTypes[i].propertyFlags & flags) == flags) {
                    auto ai = info<VkMemoryAllocateInfo>(VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO);
                    ai.allocationSize = need.size; ai.memoryTypeIndex = i;
                    VkDeviceMemory out{};
                    check(vkAllocateMemory(device, &ai, nullptr, &out), "memory");
                    return out;
                }
        throw std::runtime_error("memory type");
    }
    // All buffers are host visible and coherent. Growing drops the contents.
    void reserve(Buffer& b, VkDeviceSize size, VkBufferUsageFlags usage, VkMemoryPropertyFlags preferred = 0) {
        if (b.size >= size) return;
        drop(b);
        auto bi = info<VkBufferCreateInfo>(VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO);
        bi.size = std::max<VkDeviceSize>(size + size / 4, 65536); bi.usage = usage;
        check(vkCreateBuffer(device, &bi, nullptr, &b.buffer), "buffer");
        VkMemoryRequirements need{};
        vkGetBufferMemoryRequirements(device, b.buffer, &need);
        b.memory = allocate(need, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT, preferred);
        check(vkBindBufferMemory(device, b.buffer, b.memory, 0), "bind buffer");
        void* map = nullptr;
        check(vkMapMemory(device, b.memory, 0, VK_WHOLE_SIZE, 0, &map), "map");
        b.map = static_cast<uint8_t*>(map);
        b.size = bi.size;
    }
    void create(Image& out, VkFormat format, uint32_t w, uint32_t h, uint32_t levels, uint32_t layers, VkImageUsageFlags usage, uint32_t depth = 0, VkImageCreateFlags flags = 0) {
        auto ii = info<VkImageCreateInfo>(VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO);
        ii.flags = flags;
        ii.imageType = depth ? VK_IMAGE_TYPE_3D : VK_IMAGE_TYPE_2D; ii.format = format; ii.extent = {w, h, std::max(depth, 1u)};
        ii.mipLevels = levels; ii.arrayLayers = layers; ii.samples = VK_SAMPLE_COUNT_1_BIT;
        ii.tiling = VK_IMAGE_TILING_OPTIMAL; ii.usage = usage;
        check(vkCreateImage(device, &ii, nullptr, &out.image), "image");
        VkMemoryRequirements need{};
        vkGetImageMemoryRequirements(device, out.image, &need);
        out.bytes = need.size;
        out.memory = allocate(need, 0, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        check(vkBindImageMemory(device, out.image, out.memory, 0), "bind image");
    }
    void barrier(VkImage image, VkImageAspectFlags part, VkImageLayout from, VkImageLayout to, VkAccessFlags source, VkAccessFlags target,
                 VkPipelineStageFlags before, VkPipelineStageFlags after) {
        auto b = info<VkImageMemoryBarrier>(VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER);
        b.srcAccessMask = source; b.dstAccessMask = target; b.oldLayout = from; b.newLayout = to;
        b.srcQueueFamilyIndex = b.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED; b.image = image;
        b.subresourceRange = {part, 0, VK_REMAINING_MIP_LEVELS, 0, VK_REMAINING_ARRAY_LAYERS};
        vkCmdPipelineBarrier(cb, before, after, 0, 0, nullptr, 0, nullptr, 1, &b);
    }
    bool supports(VkFormat format, VkFormatFeatureFlags flags) const {
#if defined(DRAW_WITHOUT_DEPTH24)
        if (format == VK_FORMAT_D24_UNORM_S8_UINT) return false; // For tests.
#endif
        VkFormatProperties p{};
        vkGetPhysicalDeviceFormatProperties(physical, format, &p);
        return (p.optimalTilingFeatures & flags) == flags;
    }

    // `depth` is a `depth_key`.
    VkRenderPass pass(const Formats& formats, bool load, uint32_t count, uint32_t depth) {
        VkRenderPass& out = passes[{formats, {load, count, depth}}];
        if (out) return out;
        VkAttachmentDescription a{};
        a.samples = VK_SAMPLE_COUNT_1_BIT;
        a.loadOp = load ? VK_ATTACHMENT_LOAD_OP_LOAD : VK_ATTACHMENT_LOAD_OP_DONT_CARE;
        a.storeOp = VK_ATTACHMENT_STORE_OP_STORE;
        a.stencilLoadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE; a.stencilStoreOp = VK_ATTACHMENT_STORE_OP_DONT_CARE;
        a.initialLayout = a.finalLayout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL;
        std::vector<VkAttachmentDescription> all(count, a);
        std::vector<VkAttachmentReference> refs;
        for (uint32_t i = 0; i < count; ++i) {
            all[i].format = kFormats[formats[i]].vk;
            refs.push_back({i, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL});
        }
        VkSubpassDescription sub{};
        sub.pipelineBindPoint = VK_PIPELINE_BIND_POINT_GRAPHICS; sub.colorAttachmentCount = count; sub.pColorAttachments = refs.data();
        const VkAttachmentReference last{count, VK_IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL};
        if (depth) {
            a.format = kFormats[depth - 1].vk; a.loadOp = VK_ATTACHMENT_LOAD_OP_LOAD;
            if (depth - 1 == kPacked) { a.stencilLoadOp = VK_ATTACHMENT_LOAD_OP_LOAD; a.stencilStoreOp = VK_ATTACHMENT_STORE_OP_STORE; }
            a.initialLayout = a.finalLayout = last.layout;
            all.push_back(a);
            sub.pDepthStencilAttachment = &last;
        }
        // Orders passes on one target. Every other use has its own barrier.
        VkSubpassDependency before{};
        before.srcSubpass = VK_SUBPASS_EXTERNAL; before.dstSubpass = 0;
        const auto orders = [&](VkImageLayout layout, VkAccessFlags writes) {
            const auto [stages, accesses] = use(layout);
            before.srcStageMask |= stages; before.dstStageMask |= stages;
            before.srcAccessMask |= writes; before.dstAccessMask |= accesses;
        };
        if (count) orders(VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL, VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT);
        if (depth) orders(last.layout, VK_ACCESS_DEPTH_STENCIL_ATTACHMENT_WRITE_BIT);
        auto ri = info<VkRenderPassCreateInfo>(VK_STRUCTURE_TYPE_RENDER_PASS_CREATE_INFO);
        ri.attachmentCount = uint32_t(all.size()); ri.pAttachments = all.data(); ri.subpassCount = 1; ri.pSubpasses = &sub;
        ri.dependencyCount = (count || depth) ? 1 : 0; ri.pDependencies = &before;
        check(vkCreateRenderPass(device, &ri, nullptr, &out), "render pass");
        return out;
    }
    Target& target(uint64_t id, uint32_t format, uint32_t w, uint32_t h) {
        auto found = targets.find(id);
        if (found != targets.end()) {
            const Target& t = found->second;
            if (t.format != format || t.width != w || t.height != h) throw std::runtime_error("target shape");
            return found->second;
        }
        auto old = std::find_if(spare.begin(), spare.end(), [&](const Target& t) {
            return t.format == format && t.width == w && t.height == h; });
        if (old != spare.end()) {
            Target t = std::move(*old);
            spare.erase(old);
            spare_bytes -= t.image.bytes;
            t.layout = VK_IMAGE_LAYOUT_UNDEFINED;
            return targets.emplace(id, std::move(t)).first->second;
        }
        Target t;
        t.format = format; t.width = w; t.height = h;
        try {
            const bool read = !is_depth(format) || supports(kFormats[format].vk, VK_FORMAT_FEATURE_SAMPLED_IMAGE_BIT);
            const VkImageUsageFlags usage = (is_depth(format) ? VK_IMAGE_USAGE_DEPTH_STENCIL_ATTACHMENT_BIT : VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT) |
                (read ? VK_IMAGE_USAGE_SAMPLED_BIT : 0);
            create(t.image, kFormats[format].vk, w, h, 1, 1, usage | VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT);
            auto vi = info<VkImageViewCreateInfo>(VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO);
            vi.image = t.image.image; vi.viewType = VK_IMAGE_VIEW_TYPE_2D; vi.format = kFormats[format].vk;
            vi.subresourceRange = {aspect(format), 0, 1, 0, 1};
            check(vkCreateImageView(device, &vi, nullptr, &t.image.view), "target view");
            if (!is_depth(format)) {
                auto fi = info<VkFramebufferCreateInfo>(VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO);
                fi.renderPass = pass({format}, true, 1, 0); fi.attachmentCount = 1; fi.pAttachments = &t.image.view;
                fi.width = w; fi.height = h; fi.layers = 1;
                check(vkCreateFramebuffer(device, &fi, nullptr, &t.framebuffer), "framebuffer");
            }
        } catch (...) { drop(t); throw; }
        return targets.emplace(id, std::move(t)).first->second;
    }
    // All of them exist. The depth can be larger than the others.
    VkFramebuffer framebuffer(const DrawRequest& r, const Outputs& ids) {
        if (!r.target && !r.depth) {
            VkFramebuffer& out = empty_framebuffers[{r.size[0], r.size[1]}];
            if (out) return out;
            auto fi = info<VkFramebufferCreateInfo>(VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO);
            fi.renderPass = pass(formats(r), true, 0, 0);
            fi.attachmentCount = 0; fi.pAttachments = nullptr;
            fi.width = r.size[0]; fi.height = r.size[1]; fi.layers = 1;
            check(vkCreateFramebuffer(device, &fi, nullptr, &out), "framebuffer");
            return out;
        }
        if (colors(r) == 1 && !r.depth) return targets.at(r.target).framebuffer;
        std::array<VkImageView, kOutputs + 1> key{};
        std::vector<VkImageView> views;
        for (size_t i = 0; i < ids.size(); ++i) if (ids[i]) views.push_back(key[i] = targets.at(ids[i]).image.view);
        if (joined.size() >= kJoined && !joined.count(key)) {
            for (const auto& f : joined) later(f.second);
            joined.clear();
        }
        VkFramebuffer& out = joined[key];
        if (out) return out;
        auto fi = info<VkFramebufferCreateInfo>(VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO);
        fi.renderPass = pass(formats(r), true, colors(r), depth_key(r));
        fi.attachmentCount = uint32_t(views.size()); fi.pAttachments = views.data();
        fi.width = r.size[0]; fi.height = r.size[1]; fi.layers = 1;
        check(vkCreateFramebuffer(device, &fi, nullptr, &out), "framebuffer");
        return out;
    }
    // Earlier commands may still use the image, so an undefined layout waits too.
    static std::pair<VkPipelineStageFlags, VkAccessFlags> use(VkImageLayout layout) {
        switch (layout) {
            case VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL: return {VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
                VK_ACCESS_COLOR_ATTACHMENT_READ_BIT | VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT};
            case VK_IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL:
                return {VK_PIPELINE_STAGE_EARLY_FRAGMENT_TESTS_BIT | VK_PIPELINE_STAGE_LATE_FRAGMENT_TESTS_BIT,
                    VK_ACCESS_DEPTH_STENCIL_ATTACHMENT_READ_BIT | VK_ACCESS_DEPTH_STENCIL_ATTACHMENT_WRITE_BIT};
            case VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL: return {VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT, VK_ACCESS_SHADER_READ_BIT};
            case VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL: return {VK_PIPELINE_STAGE_TRANSFER_BIT, VK_ACCESS_TRANSFER_READ_BIT};
            case VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL: return {VK_PIPELINE_STAGE_TRANSFER_BIT, VK_ACCESS_TRANSFER_WRITE_BIT};
            case VK_IMAGE_LAYOUT_GENERAL: return {VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
                VK_ACCESS_SHADER_READ_BIT | VK_ACCESS_SHADER_WRITE_BIT};
            default: return {VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, VK_ACCESS_MEMORY_WRITE_BIT};
        }
    }
    template <class T> void transition(T& t, VkImageLayout to) {
        // Two uploads in a row still have to happen in order.
        if (t.layout == to && to != VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL) return;
        const auto [before, source] = use(t.layout);
        const auto [after, target] = use(to);
        barrier(t.image.image, aspect(t.format), t.layout, to, source, target, before | (t.early ? VK_PIPELINE_STAGE_VERTEX_SHADER_BIT : 0), after);
        t.layout = to;
        t.early = false;
    }
    // Vertices run long before the fragments that most images are made for, so
    // they only wait for an image if they read it. Not inside a render pass.
    template <class T> void show_vertices(T& t, VkImageAspectFlags part) {
        if (t.early) return;
        barrier(t.image.image, part, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL, 0, VK_ACCESS_SHADER_READ_BIT,
            VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT, VK_PIPELINE_STAGE_VERTEX_SHADER_BIT);
        t.early = true;
    }
    static bool by_vertices(const DrawRequest& r, uint32_t texture) { return texture + r.vertex_textures >= r.texture_count; }

    void wait(Frame& f) {
        if (!f.submitted) return;
        check(vkWaitForFences(device, 1, &f.fence, VK_TRUE, 10'000'000'000ull), "wait");
        f.submitted = false;
        bury(f.serial); // Frames finish in order.
        if (!f.counted) return;
        std::array<uint64_t, kFrameDraws> samples{};
        check(vkGetQueryPoolResults(device, query, first_query(f) + f.queries - f.counted, f.counted, sizeof(samples), samples.data(), sizeof(uint64_t), VK_QUERY_RESULT_64_BIT | VK_QUERY_RESULT_WAIT_BIT), "query");
        passed = std::accumulate(samples.begin(), samples.begin() + f.counted, passed);
        f.counted = 0;
    }
    // Each frame has a query for every draw it can hold.
    uint32_t first_query(const Frame& f) const { return uint32_t(&f - &frames[0]) * kFrameDraws; }
    void take_passed(DrawRequest& r) {
        finish();
        r.passed = passed;
        passed = 0;
    }
    void forget_passed() {
        for (auto& f : frames) f.counted = 0;
        passed = 0;
    }
    void end_pass() {
        if (open_pass) vkCmdEndRenderPass(cb);
        open_pass = false;
    }
    // Hand the recorded commands over and return their frame.
    Frame& submit() {
        Frame& f = frames[current];
        if (!f.recording) return f;
        end_pass();
        f.recording = false; cb = {};
        check(vkEndCommandBuffer(f.cb), "end");
        check(vkResetFences(device, 1, &f.fence), "reset fence");
        auto si = info<VkSubmitInfo>(VK_STRUCTURE_TYPE_SUBMIT_INFO);
        si.commandBufferCount = 1; si.pCommandBuffers = &f.cb;
        check(vkQueueSubmit(queue, 1, &si, f.fence), "submit");
        f.submitted = true;
        current = (current + 1) % kFrames;
        return f;
    }
    // Wait for everything, so that any object can be destroyed.
    void finish() {
        submit();
        for (auto& f : frames) wait(f);
        bury(serial);
    }
    // A recording frame with this much room.
    Frame& record(VkDeviceSize bytes) {
        // Every bank is bound with its largest size, also the last one.
        bytes += kBankBytes;
        if (frames[current].recording && (frames[current].used + bytes > frames[current].arena.size || frames[current].draws >= kFrameDraws)) submit();
        Frame& f = frames[current];
        if (f.recording) return f;
        wait(f);
        reserve(f.arena, std::max(bytes, kArenaBytes), VK_BUFFER_USAGE_TRANSFER_SRC_BIT | VK_BUFFER_USAGE_TRANSFER_DST_BIT | VK_BUFFER_USAGE_VERTEX_BUFFER_BIT | VK_BUFFER_USAGE_INDEX_BUFFER_BIT | VK_BUFFER_USAGE_UNIFORM_BUFFER_BIT);
        f.used = 0; f.draws = 0; f.queries = 0; f.counted = 0; f.serial = ++serial;
        check(vkResetDescriptorPool(device, f.descriptors, 0), "reset descriptors");
        check(vkResetCommandBuffer(f.cb, 0), "reset commands");
        auto begin = info<VkCommandBufferBeginInfo>(VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO);
        begin.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
        check(vkBeginCommandBuffer(f.cb, &begin), "begin");
        cb = f.cb; f.recording = true;
        vkCmdResetQueryPool(cb, query, first_query(f), kFrameDraws);
        return f;
    }
    static constexpr VkDeviceSize padded(VkDeviceSize n) { return (n + 255) & ~VkDeviceSize{255}; }
    // Offset of a copy in the frame. Every alignment Vulkan may ask for divides 256.
    VkDeviceSize place(Frame& f, const void* bytes, VkDeviceSize length) {
        const VkDeviceSize at = f.used;
        if (length) std::memcpy(f.arena.map + at, bytes, length);
        f.used += padded(length);
        return at;
    }

    // The same module with the promise that infinities, numbers that are none and
    // the sign of zero matter. Without it a compiler may assume there are none,
    // and guest programs do compare and clamp them.
    static std::vector<uint32_t> with_odd_numbers(const uint32_t* code, uint32_t words) {
        constexpr uint32_t kCapability = 17, kExtension = 10, kEntryPoint = 15, kExecutionMode = 16;
        constexpr uint32_t kPreserve = 4466, kPreserveMode = 4461;
        std::vector<uint32_t> out(code, code + std::min(words, 5u));
        uint32_t entry = 0;
        bool extension = false, mode = false;
        for (uint32_t at = 5; at < words;) {
            const uint32_t op = code[at] & 0xffff, length = code[at] >> 16;
            if (length == 0 || length > words - at) return {code, code + words};
            if (op != kCapability && !extension) {
                out.insert(out.end(), {2u << 16 | kCapability, kPreserve});
                char name[24] = "SPV_KHR_float_controls";
                uint32_t text[6];
                std::memcpy(text, name, sizeof text);
                out.push_back(7u << 16 | kExtension);
                out.insert(out.end(), text, text + 6);
                extension = true;
            }
            if (entry && op != kEntryPoint && !mode) {
                out.insert(out.end(), {4u << 16 | kExecutionMode, entry, kPreserveMode, 32});
                mode = true;
            }
            if (op == kEntryPoint && length > 2) entry = code[at + 2];
            out.insert(out.end(), code + at, code + at + length);
            at += length;
        }
        return out;
    }

    Program& program(const DrawRequest& r) {
        auto found = programs.find(r.program);
        if (found != programs.end()) return found->second;
        Program p;
        try {
            const auto module = [&](const uint32_t* code, uint32_t words) {
                auto mi = info<VkShaderModuleCreateInfo>(VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO);
                std::vector<uint32_t> careful;
                if (keeps_odd) {
                    careful = with_odd_numbers(code, words);
                    code = careful.data(); words = uint32_t(careful.size());
                }
                mi.codeSize = words * 4u; mi.pCode = code;
                VkShaderModule out{};
                check(vkCreateShaderModule(device, &mi, nullptr, &out), "shader");
                return out;
            };
            p.vertex = module(r.vertex_code, r.vertex_words);
            if (r.fragment_words) p.fragment = module(r.fragment_code, r.fragment_words);
            const uint32_t counts[]{r.bank_count, r.texture_count, r.storage_count};
            const VkDescriptorType set_types[]{VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER,
                VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE};
            for (int s = 0; s < 3; ++s) {
                std::vector<VkDescriptorSetLayoutBinding> bindings(counts[s]);
                const VkShaderStageFlags both = VK_SHADER_STAGE_FRAGMENT_BIT | VK_SHADER_STAGE_VERTEX_BIT;
                for (uint32_t i = 0; i < counts[s]; ++i) {
                    const VkShaderStageFlags one = s == 1 && by_vertices(r, i) ? VK_SHADER_STAGE_VERTEX_BIT : VK_SHADER_STAGE_FRAGMENT_BIT;
                    const VkShaderStageFlags seen = s == 0 && r.raw ? both : one;
                    bindings[i] = {i, set_types[s], 1, seen, nullptr};
                }
                if (s == 2 && r.marks) bindings.push_back({kMarkBinding, VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, 1, VK_SHADER_STAGE_FRAGMENT_BIT, nullptr});
                auto si = info<VkDescriptorSetLayoutCreateInfo>(VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO);
                si.bindingCount = uint32_t(bindings.size()); si.pBindings = bindings.data();
                const std::vector<VkDescriptorBindingFlagsEXT> late(bindings.size(), VK_DESCRIPTOR_BINDING_UPDATE_AFTER_BIND_BIT_EXT);
                auto flags = info<VkDescriptorSetLayoutBindingFlagsCreateInfoEXT>(
                    VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_BINDING_FLAGS_CREATE_INFO_EXT);
                flags.bindingCount = uint32_t(late.size()); flags.pBindingFlags = late.data();
                if (s == 1 && r.texture_count > few_textures) {
                    si.flags = VK_DESCRIPTOR_SET_LAYOUT_CREATE_UPDATE_AFTER_BIND_POOL_BIT_EXT; si.pNext = &flags;
                }
                check(vkCreateDescriptorSetLayout(device, &si, nullptr, &p.sets[s]), "set layout");
            }
            auto li = info<VkPipelineLayoutCreateInfo>(VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO);
            li.setLayoutCount = 3; li.pSetLayouts = p.sets;
            check(vkCreatePipelineLayout(device, &li, nullptr, &p.layout), "pipeline layout");
        } catch (...) { drop(p); throw; }
        return programs.emplace(r.program, p).first->second;
    }
    VkPipeline pipeline(Program& p, const DrawRequest& r) {
        const uint32_t count = colors(r);
        Key key{count, depth_key(r)};
        if (r.depth) { key[2] = r.depth_function; key[3] = r.depth_write; }
        if (r.stencil) {
            key[4] = 1; std::copy(r.stencil_operations, r.stencil_operations + 3, key.begin() + 5);
            key[8] = r.stencil_function; key[9] = r.stencil_compare_mask; key[10] = r.stencil_write_mask;
        }
        const Formats all = formats(r);
        std::copy(all.begin(), all.end(), key.begin() + 11);
        std::copy(r.blends, r.blends + kOutputs, key.begin() + 11 + kOutputs);
        // The number of attributes belongs to the program.
        key[11 + 2 * kOutputs] = r.raw != 0; key[12 + 2 * kOutputs] = r.cull; key[13 + 2 * kOutputs] = r.clockwise;
        key[14 + 2 * kOutputs] = r.clamp;
        auto found = p.pipelines.find(key);
        if (found != p.pipelines.end()) return found->second;
        VkPipelineShaderStageCreateInfo stages[2]{};
        for (int i = 0; i < 2; ++i) {
            stages[i].sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
            stages[i].stage = i ? VK_SHADER_STAGE_FRAGMENT_BIT : VK_SHADER_STAGE_VERTEX_BIT;
            stages[i].module = i ? p.fragment : p.vertex; stages[i].pName = "main";
        }
        std::vector<VkVertexInputAttributeDescription> attributes(r.varyings + 1);
        for (uint32_t i = 0; i <= r.varyings; ++i) attributes[i] = {i, 0, r.raw ? VK_FORMAT_R32G32B32A32_UINT : VK_FORMAT_R32G32B32A32_SFLOAT, 16 * i};
        const VkVertexInputBindingDescription binding{0, 16 * (r.varyings + 1), VK_VERTEX_INPUT_RATE_VERTEX};
        auto input = info<VkPipelineVertexInputStateCreateInfo>(VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO);
        input.vertexBindingDescriptionCount = 1; input.pVertexBindingDescriptions = &binding;
        input.vertexAttributeDescriptionCount = r.varyings + 1; input.pVertexAttributeDescriptions = attributes.data();
        auto assembly = info<VkPipelineInputAssemblyStateCreateInfo>(VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO);
        assembly.topology = VK_PRIMITIVE_TOPOLOGY_TRIANGLE_LIST;
        auto viewport = info<VkPipelineViewportStateCreateInfo>(VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO);
        viewport.viewportCount = 1; viewport.scissorCount = 1;
        auto raster = info<VkPipelineRasterizationStateCreateInfo>(VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO);
        raster.polygonMode = VK_POLYGON_MODE_FILL; raster.cullMode = r.cull; raster.lineWidth = 1;
        raster.frontFace = r.clockwise ? VK_FRONT_FACE_CLOCKWISE : VK_FRONT_FACE_COUNTER_CLOCKWISE;
        raster.depthClampEnable = r.clamp != 0;
        auto samples = info<VkPipelineMultisampleStateCreateInfo>(VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO);
        samples.rasterizationSamples = VK_SAMPLE_COUNT_1_BIT;
        std::vector<VkPipelineColorBlendAttachmentState> attachments(count);
        for (uint32_t i = 0; i < count; ++i) {
            const uint32_t word = r.blends[i];
            const auto factor = [&](uint32_t at) { return kFactors[word >> at & 15]; };
            attachments[i].colorWriteMask = 15;
            // The four bits above the marker name the channels that stay.
            const VkColorComponentFlags written = ~word >> 17 & 15;
            const bool plain = (word & 0xffff) == kReplace;
            if (word) attachments[i] = {!plain, factor(0), factor(4), VK_BLEND_OP_ADD, factor(8), factor(12), VK_BLEND_OP_ADD, written};
        }
        auto blend = info<VkPipelineColorBlendStateCreateInfo>(VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO);
        blend.attachmentCount = count; blend.pAttachments = attachments.data();
        auto depth = info<VkPipelineDepthStencilStateCreateInfo>(VK_STRUCTURE_TYPE_PIPELINE_DEPTH_STENCIL_STATE_CREATE_INFO);
        // The functions have the order of Vulkan.
        depth.depthTestEnable = r.depth != 0; depth.depthWriteEnable = r.depth && r.depth_write;
        depth.depthCompareOp = VkCompareOp(key[2]);
        depth.stencilTestEnable = r.stencil != 0;
        // Triangles of either side: the caller chose the test.
        depth.front = depth.back = {VkStencilOp(key[5]), VkStencilOp(key[7]), VkStencilOp(key[6]), VkCompareOp(key[8]), key[9], key[10], 0};
        const VkDynamicState states[]{VK_DYNAMIC_STATE_VIEWPORT, VK_DYNAMIC_STATE_SCISSOR, VK_DYNAMIC_STATE_STENCIL_REFERENCE};
        auto dynamic = info<VkPipelineDynamicStateCreateInfo>(VK_STRUCTURE_TYPE_PIPELINE_DYNAMIC_STATE_CREATE_INFO);
        dynamic.dynamicStateCount = 3; dynamic.pDynamicStates = states;
        auto gi = info<VkGraphicsPipelineCreateInfo>(VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO);
        gi.stageCount = r.fragment_words ? 2 : 1; gi.pStages = stages; gi.pVertexInputState = &input; gi.pInputAssemblyState = &assembly;
        gi.pViewportState = &viewport; gi.pRasterizationState = &raster; gi.pMultisampleState = &samples;
        gi.pColorBlendState = &blend; gi.pDepthStencilState = &depth; gi.pDynamicState = &dynamic; gi.layout = p.layout; gi.renderPass = pass(formats(r), true, count, depth_key(r));
        VkPipeline out{};
        check(vkCreateGraphicsPipelines(device, cache, 1, &gi, nullptr, &out), "pipeline");
        p.pipelines.emplace(key, out);
        // Android can end the app at any time. Each store writes everything
        // again, so they become rarer as it grows.
        if (++unsaved >= save_after) { save_cache(); save_after *= 2; }
        return out;
    }

    VkSampler sampler(const DrawTexture& t) {
        std::array<uint32_t, 8> key{t.wrap[0], t.wrap[1], t.wrap[2], t.linear, t.linear_mips, 0, 0, t.reduction};
        std::memcpy(&key[5], t.lod, 8);
        VkSampler& out = samplers[key];
        if (out) return out;
        auto si = info<VkSamplerCreateInfo>(VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO);
        auto rm = info<VkSamplerReductionModeCreateInfoEXT>(VK_STRUCTURE_TYPE_SAMPLER_REDUCTION_MODE_CREATE_INFO_EXT);
        if (t.reduction) {
            rm.reductionMode = t.reduction == 1 ? VK_SAMPLER_REDUCTION_MODE_MIN_EXT : VK_SAMPLER_REDUCTION_MODE_MAX_EXT;
            si.pNext = &rm;
        }
        si.magFilter = si.minFilter = t.linear ? VK_FILTER_LINEAR : VK_FILTER_NEAREST;
        si.mipmapMode = t.linear_mips ? VK_SAMPLER_MIPMAP_MODE_LINEAR : VK_SAMPLER_MIPMAP_MODE_NEAREST;
        si.addressModeU = kWraps.at(t.wrap[0]); si.addressModeV = kWraps.at(t.wrap[1]);
        si.addressModeW = kWraps.at(t.wrap[2]);
        si.minLod = t.lod[0]; si.maxLod = t.lod[1]; 
        si.borderColor = VK_BORDER_COLOR_FLOAT_TRANSPARENT_BLACK;
        for (const uint32_t wrap : t.wrap) {
            if (wrap == 4) si.borderColor = VK_BORDER_COLOR_FLOAT_OPAQUE_BLACK;
            if (wrap == 5) si.borderColor = VK_BORDER_COLOR_FLOAT_OPAQUE_WHITE;
        }
        check(vkCreateSampler(device, &si, nullptr, &out), "sampler");
        return out;
    }
    // Stencils are read from a copy with one byte for each.
    static bool takes_stencils(const DrawTexture& t, const Target& from) { return from.format == kPacked && t.format == kBytes; }
    // Room in the arena for the stencils on their way there.
    VkDeviceSize stencil_bytes(const DrawTexture& t) {
        VkDeviceSize all = 0;
        for (uint32_t i = 0; i < blobs(t); ++i)
            if (takes_stencils(t, targets.at(t.lengths[i]))) all += padded(VkDeviceSize{std::max(t.width >> i % t.levels, 1u)} * std::max(t.height >> i % t.levels, 1u));
        return all;
    }
    // Layers, levels, a part of a larger target, and what the draw itself writes are copied before they are read.
    bool is_copied(const DrawTexture& t, const Outputs& written) {
        if (std::find(written.begin(), written.end(), t.lengths[0]) != written.end()) return true;
        const Target& from = targets.at(t.lengths[0]);
        return blobs(t) > 1 || from.width != t.width || from.height != t.height || takes_stencils(t, from);
    }
    // The up-to-date copy of these targets, if there is one.
    Stack* stacked(const DrawTexture& t) {
        for (auto& s : stacks) {
            if (s.format != t.format || s.width != t.width || s.height != t.height || s.levels != t.levels || s.volume != is_volume(t) || !std::equal(s.ids.begin(), s.ids.end(), t.lengths, t.lengths + blobs(t))) continue;
            for (uint32_t i = 0; i < blobs(t); ++i) if (s.versions[i] != targets.at(s.ids[i]).version) return nullptr;
            return &s;
        }
        return nullptr;
    }
    // Copies the layers and levels that changed, which cannot happen inside a render pass.
    void stack(const DrawTexture& t, Frame& f) {
        const std::vector<uint64_t> ids(t.lengths, t.lengths + blobs(t));
        auto found = std::find_if(stacks.begin(), stacks.end(), [&](const Stack& s) { return s.ids == ids && s.format == t.format && s.levels == t.levels && s.volume == is_volume(t) && s.width == t.width && s.height == t.height; });
        if (found == stacks.end()) {
            found = std::find_if(stacks.begin(), stacks.end(), [&](const Stack& s) {
                return !s.ids[0] && s.ids.size() == ids.size() && s.levels == t.levels && s.volume == is_volume(t) && s.format == t.format && s.width == t.width && s.height == t.height; });
            if (found == stacks.end()) {
                Stack made;
                made.format = t.format; made.width = t.width; made.height = t.height; made.levels = t.levels; made.volume = is_volume(t);
                try {
                    create(made.image, kFormats[t.format].vk, t.width, t.height, t.levels, made.volume ? 1 : t.layers,
                        VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT, made.volume ? t.layers : 0);
                } catch (...) { drop(made); throw; }
                stacks.push_back(std::move(made));
                found = stacks.end() - 1;
            }
            found->ids = ids; found->versions.assign(ids.size(), 0);
            found->layout = VK_IMAGE_LAYOUT_UNDEFINED;
        }
        transition(*found, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL);
        for (uint32_t i = 0; i < blobs(t); ++i) {
            const uint32_t level = i % t.levels;
            Target& from = targets.at(ids[i]);
            if (found->versions[i] == from.version) continue;
            transition(from, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL);
            if (takes_stencils(t, from)) {
                VkBufferImageCopy c{};
                c.bufferOffset = f.used;
                c.imageSubresource = {VK_IMAGE_ASPECT_STENCIL_BIT, 0, 0, 1};
                c.imageExtent = {std::max(t.width >> level, 1u), std::max(t.height >> level, 1u), 1};
                f.used += padded(VkDeviceSize{c.imageExtent.width} * c.imageExtent.height);
                vkCmdCopyImageToBuffer(cb, from.image.image, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, f.arena.buffer, 1, &c);
                auto b = info<VkBufferMemoryBarrier>(VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER);
                b.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT; b.dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT;
                b.srcQueueFamilyIndex = b.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
                b.buffer = f.arena.buffer; b.offset = c.bufferOffset; b.size = f.used - c.bufferOffset;
                vkCmdPipelineBarrier(cb, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0, nullptr, 1, &b, 0, nullptr);
                c.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, level, found->volume ? 0 : i / t.levels, 1};
                if (found->volume) c.imageOffset.z = int32_t(i);
                vkCmdCopyBufferToImage(cb, f.arena.buffer, found->image.image, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1, &c);
                found->versions[i] = from.version;
                continue;
            }
            VkImageCopy c{};
            c.srcSubresource = {aspect(t.format), 0, 0, 1}; c.dstSubresource = {aspect(t.format), level, found->volume ? 0 : i / t.levels, 1};
            if (found->volume) c.dstOffset.z = int32_t(i);
            c.extent = {std::max(t.width >> level, 1u), std::max(t.height >> level, 1u), 1};
            vkCmdCopyImage(cb, from.image.image, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, found->image.image, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1, &c);
            found->versions[i] = from.version;
        }
        transition(*found, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL);
    }
    // A new texture is uploaded, which cannot happen inside a render pass.
    VkImageView texture(const DrawTexture& t, const Outputs& written, Frame& f) {
        const Format format = kFormats.at(t.format);
        if (t.resident) {
            if (is_copied(t, written)) {
                Stack* from = stacked(t);
                if (!from) throw std::runtime_error("stack");
                from->used = ++clock;
                return view(from->image.image, from->views, t, format.vk);
            }
            Target& from = targets.at(t.lengths[0]);
            return view(from.image.image, from.views, t, format.vk);
        }
        auto found = textures.find(t.key);
        if (found == textures.end()) {
            Texture made;
            try {
                create(made.image, format.vk, t.width, t.height, t.levels, is_volume(t) ? 1 : t.layers,
                    VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT, is_volume(t) ? t.layers : 0,
                    is_cube(t) ? VK_IMAGE_CREATE_CUBE_COMPATIBLE_BIT : 0);
            } catch (...) { drop(made); throw; }
            found = textures.emplace(t.key, made).first;
            const VkImage image = made.image.image;
            barrier(image, VK_IMAGE_ASPECT_COLOR_BIT, VK_IMAGE_LAYOUT_UNDEFINED, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 0, VK_ACCESS_TRANSFER_WRITE_BIT,
                VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT);
            std::vector<VkBufferImageCopy> copies;
            for (uint32_t layer = 0; layer < blobs(t) / t.levels; ++layer)
                for (uint32_t level = 0; level < t.levels; ++level) {
                    const uint32_t i = layer * t.levels + level;
                    VkBufferImageCopy c{};
                    c.bufferOffset = place(f, t.texels[i], t.lengths[i]); c.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, level, layer, is_cube(t) ? 6u : 1u};
                    c.imageExtent = {std::max(t.width >> level, 1u), std::max(t.height >> level, 1u), is_volume(t) ? t.layers : 1};
                    copies.push_back(c);
                }
            vkCmdCopyBufferToImage(cb, f.arena.buffer, image, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, uint32_t(copies.size()), copies.data());
            barrier(image, VK_IMAGE_ASPECT_COLOR_BIT, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL, VK_ACCESS_TRANSFER_WRITE_BIT,
                VK_ACCESS_SHADER_READ_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT);
        }
        return view(found->second.image.image, found->second.views, t, format.vk);
    }
    VkImageView view(VkImage image, std::map<std::array<uint32_t, 5>, VkImageView>& views, const DrawTexture& t, VkFormat format) {
        VkImageView& out = views[{t.swizzle[0], t.swizzle[1], t.swizzle[2], t.swizzle[3], t.kind}];
        if (out) return out;
        auto vi = info<VkImageViewCreateInfo>(VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO);
        vi.image = image; vi.format = format;
        vi.viewType = is_volume(t) ? VK_IMAGE_VIEW_TYPE_3D : is_cube(t) ? VK_IMAGE_VIEW_TYPE_CUBE : t.kind ? VK_IMAGE_VIEW_TYPE_2D_ARRAY : VK_IMAGE_VIEW_TYPE_2D;
        vi.components = {kSwizzles.at(t.swizzle[0]), kSwizzles.at(t.swizzle[1]), kSwizzles.at(t.swizzle[2]), kSwizzles.at(t.swizzle[3])};
        vi.subresourceRange = {sampled(t.format), 0, t.levels, 0, t.kind == 1 || is_cube(t) ? t.layers : 1};
        check(vkCreateImageView(device, &vi, nullptr, &out), "texture view");
        return out;
    }
    void retire(const DrawRequest& r) {
        for (uint32_t i = 0; i < r.retired_count; ++i) {
            if (auto t = textures.find(r.retired[i]); t != textures.end()) {
                later(std::move(t->second)); textures.erase(t);
            }
            if (auto t = targets.find(r.retired[i]); t != targets.end()) {
                const auto uses = [&](const Outputs& o) { return std::find(o.begin(), o.end(), r.retired[i]) != o.end(); };
                if (open_pass && uses(open_target)) end_pass();
                // Its image may serve other targets later.
                for (auto& s : stacks) if (std::find(s.ids.begin(), s.ids.end(), r.retired[i]) != s.ids.end()) std::fill(s.ids.begin(), s.ids.end(), 0);
                spare_bytes += t->second.image.bytes;
                spare.push_back(std::move(t->second)); targets.erase(t);
            }
        }
        while (stacks.size() > kStacks) {
            auto old = std::min_element(stacks.begin(), stacks.end(), [](const Stack& a, const Stack& b) { return a.used < b.used; });
            later(std::move(*old)); stacks.erase(old);
        }
        while (spare.size() > kSpareTargets || spare_bytes > kSpareBytes) {
            const VkImageView view = spare.front().image.view;
            for (auto f = joined.begin(); f != joined.end();) {
                if (std::find(f->first.begin(), f->first.end(), view) == f->first.end()) { ++f; continue; }
                later(f->second); f = joined.erase(f);
            }
            spare_bytes -= spare.front().image.bytes;
            later(std::move(spare.front())); spare.pop_front();
        }
    }

    // Everything that can be refused, before any state changes.
    void validate(const DrawRequest& r) const {
        const auto& limits = properties.limits;
        const uint32_t w = r.size[0], h = r.size[1];
        const uint32_t* a = r.region;
        const bool draws = r.operation == kDraw;
        if (r.format >= kFormats.size()) throw Refused{kFormat};
        if (!w || !h || w > std::min(limits.maxFramebufferWidth, limits.maxImageDimension2D) || h > std::min(limits.maxFramebufferHeight, limits.maxImageDimension2D) ||
            a[0] >= a[2] || a[1] >= a[3] || a[2] > w || a[3] > h ||
            (!draws && r.operation != kCopy && r.pixels_length != (r.operation == kFill ? 1 : uint64_t(a[2] - a[0]) * (a[3] - a[1])) * kFormats[r.format].bytes)) throw Refused{kLimit};
        // Without 24-bit depths the caller draws: floats would round apart.
        const auto usable = [&](uint32_t format) {
            return supports(kFormats[format].vk, is_depth(format) ? VK_FORMAT_FEATURE_DEPTH_STENCIL_ATTACHMENT_BIT | VK_FORMAT_FEATURE_TRANSFER_SRC_BIT |
                VK_FORMAT_FEATURE_TRANSFER_DST_BIT : VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT | VK_FORMAT_FEATURE_SAMPLED_IMAGE_BIT);
        };
        if (r.target && !usable(r.format)) throw Refused::format(r.format);
        if (r.operation == kCopy) {
            if (r.other_count != 1 || r.others[0] == r.target) throw Refused{kLimit};
            auto from = targets.find(r.others[0]);
            if (from == targets.end()) throw std::runtime_error("unknown image");
            if (from->second.format != r.format || from->second.width != w || from->second.height != h) throw Refused{kLimit};
        }
        if (!draws) return;
        if (r.target ? is_depth(r.format) || !r.fragment_words : (!r.depth && !r.storage_count) || (r.storage_count && !r.fragment_words) || r.other_count) throw Refused{kLimit};
        if (r.storage_count > 4 || (r.storage_count && r.storage_count > limits.maxPerStageDescriptorStorageImages)) throw Refused{kLimit};
        if ((r.storage_count && !storage_images) || (r.marks && !fragment_writes)) throw Refused{kFormat};
        if (!quad_swap && r.fragment_words > 5) {
            for (uint32_t i = 5; i < r.fragment_words;) {
                const uint32_t w = r.fragment_code[i];
                const uint32_t op = w & 0xffff;
                const uint32_t len = std::max(w >> 16, 1u);
                if (op != 17) break; // OpCapability
                if (len >= 2 && r.fragment_code[i + 1] == 68) throw Refused{kLimit};
                i += len;
            }
        }
        if (r.depth) {
            if (!is_depth(r.depth_format) || r.depth_format >= kFormats.size() || !usable(r.depth_format)) throw Refused::format(r.depth_format);
            if (!r.load || r.depth_function > 7 || r.depth_size[0] < w || r.depth_size[1] < h ||
                std::max(r.depth_size[0], r.depth_size[1]) > limits.maxImageDimension2D) throw Refused{kLimit};
        }
        if (r.stencil && (!r.depth || r.depth_format != kPacked || std::any_of(r.stencil_operations, r.stencil_operations + 3, [](uint32_t o) { return o > 7; }) ||
                r.stencil_function > 7 || std::max({r.stencil_reference, r.stencil_compare_mask, r.stencil_write_mask}) > 255)) throw Refused{kLimit};
        if (r.other_count >= kOutputs || r.varyings + 1 > limits.maxVertexInputAttributes || (r.varyings + 1) * 16 > limits.maxVertexInputBindingStride ||
            (r.raw ? r.raw - 1 : r.varyings) * 4 > std::min(limits.maxFragmentInputComponents, limits.maxVertexOutputComponents) ||
            r.bank_count > std::min(16u, limits.maxPerStageDescriptorUniformBuffers) ||
            r.marks > 1) throw Refused{kLimit};
        if (r.raw) {
            if (!r.vertex_count || !r.index_count || r.index_count % 3 || r.cull > 3 || r.clockwise > 1 || r.clamp > 1 ||
                r.vertex_count - 1 > limits.maxDrawIndexedIndexValue ||
                *std::max_element(r.indices, r.indices + r.index_count) >= r.vertex_count) throw Refused{kLimit};
        } else if (r.index_count || r.cull || r.clockwise || r.clamp || r.vertex_textures) throw Refused{kLimit};
        if (r.clamp && !clamps) throw Refused{kLimit};
        // Apart, so that a log tells these two from the others.
        if (r.texture_count > many_textures || r.vertex_textures > r.texture_count) throw Refused{kLimit};
        if (r.count && !precise) throw Refused{kLimit};
        const Formats all = formats(r);
        for (uint32_t i = 0; i < kOutputs; ++i) {
            const uint32_t word = r.blends[i];
            if (i >= colors(r)) { if (word) throw Refused{kLimit}; continue; }
            const auto known = [&](uint32_t at) { return (word >> at & 15) < kFactors.size(); };
            if (word && ((word >> 16 & 0xffe1) != 1 || !known(0) || !known(4) || !known(8) || !known(12))) throw Refused{kLimit};
            if (all[i] >= kFormats.size() || is_depth(all[i]) || !usable(all[i])) throw Refused::format(all[i]);
            // A write mask alone needs no blending.
            if (word && (word & 0xffff) != kReplace && !supports(kFormats[all[i]].vk, VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BLEND_BIT)) throw Refused::format(all[i]);
            if (word != r.blends[0] && !independent) throw Refused{kLimit};
        }
        for (uint32_t i = 0; i < r.other_count; ++i)
            if (r.others[i] == r.target || std::find(r.others, r.others + i, r.others[i]) != r.others + i) throw Refused{kLimit};
        std::vector<uint64_t> seen_storage;
        for (uint32_t i = 0; i < r.storage_count; ++i) {
            const auto& s = r.storage[i];
            if (!s.layer_count || s.layer_count > limits.maxImageArrayLayers || !s.size[0] || !s.size[1] ||
                std::max(s.size[0], s.size[1]) > limits.maxImageDimension2D) throw Refused{kLimit};
            for (uint32_t l = 0; l < s.layer_count; ++l) {
                const uint64_t id = s.layers[l];
                if (id == r.target || id == r.depth ||
                    std::find(r.others, r.others + r.other_count, id) != r.others + r.other_count ||
                    std::find(seen_storage.begin(), seen_storage.end(), id) != seen_storage.end()) throw Refused{kLimit};
                auto from = targets.find(id);
                if (from == targets.end()) throw std::runtime_error("unknown image");
                if (is_depth(from->second.format) || kFormats[from->second.format].bytes != 4 ||
                    from->second.width != s.size[0] || from->second.height != s.size[1]) throw Refused{kFormat};
                seen_storage.push_back(id);
            }
        }
        for (uint32_t i = 0; i < r.bank_count; ++i) if (r.banks[i].length > kBankBytes) throw Refused{kLimit};
        for (uint32_t i = 0; i < r.texture_count; ++i) {
            const auto& t = r.textures[i];
            if (t.reduction > 2) throw Refused{kLimit};
            if (t.reduction && !filter_minmax) throw Refused{kFormat};
            if (t.reduction && !minmax_swizzle && (t.swizzle[0] != 2 || t.swizzle[1] != 3 || t.swizzle[2] != 4 || t.swizzle[3] != 5)) throw Refused{kFormat};
            // The caller has the same depths as floats, which more devices filter.
            if (t.format < kFormats.size() && is_depth(t.format) && t.resident &&
                !supports(kFormats[t.format].vk, VK_FORMAT_FEATURE_SAMPLED_IMAGE_BIT | (t.linear || t.linear_mips ? VK_FORMAT_FEATURE_SAMPLED_IMAGE_FILTER_LINEAR_BIT : 0) |
                    (t.reduction ? VK_FORMAT_FEATURE_SAMPLED_IMAGE_FILTER_MINMAX_BIT_EXT : 0))) throw Refused{kDepthFilter};
            if (t.format >= kFormats.size() || (is_depth(t.format) && !t.resident) || !supports(kFormats[t.format].vk, VK_FORMAT_FEATURE_SAMPLED_IMAGE_BIT |
                    (t.linear || t.linear_mips ? VK_FORMAT_FEATURE_SAMPLED_IMAGE_FILTER_LINEAR_BIT : 0) |
                    (t.reduction ? VK_FORMAT_FEATURE_SAMPLED_IMAGE_FILTER_MINMAX_BIT_EXT : 0))) throw Refused::format(t.format);
            if (t.kind > 3 || t.wrap[0] >= kWraps.size() || t.wrap[1] >= kWraps.size() || t.wrap[2] >= kWraps.size()) throw Refused{kLimit};
            if (is_volume(t) && (t.levels != 1 || (t.resident && is_depth(t.format)) || std::max({t.width, t.height, t.layers}) > limits.maxImageDimension3D)) throw Refused{kLimit};
            if (is_cube(t) && (t.resident || t.layers != 6 || t.width != t.height || t.width > limits.maxImageDimensionCube)) throw Refused{kLimit};
            if (!t.width || !t.height || std::max(t.width, t.height) > limits.maxImageDimension2D || !t.levels || t.levels > 16 ||
                !t.layers || (!is_volume(t) && t.layers > limits.maxImageArrayLayers)) throw Refused{kLimit};
            if (t.resident) {
                if (t.levels > 1 && !(std::max(t.width, t.height) >> (t.levels - 1))) throw Refused{kLimit};
                for (uint32_t n = 0; n < blobs(t); ++n) {
                    const uint32_t level = n % t.levels;
                    const uint64_t id = t.lengths[n];
                    auto from = targets.find(id);
                    if (from == targets.end()) throw std::runtime_error("unknown image");
                    if ((from->second.format != t.format && !takes_stencils(t, from->second)) || from->second.width < std::max(t.width >> level, 1u) ||
                        from->second.height < std::max(t.height >> level, 1u)) throw Refused{kLimit};
                }
                continue;
            }
            for (uint32_t n = 0; n < blobs(t); ++n) {
                const uint32_t level = n % t.levels;
                if (t.lengths[n] != uint64_t(std::max(t.width >> level, 1u)) * std::max(t.height >> level, 1u) * (is_whole(t) ? t.layers : 1) * kFormats[t.format].bytes) throw Refused{kLimit};
            }
        }
    }

    void run(DrawRequest& r) {
        retire(r);
        if (r.operation == kRetire) return;
        if (r.operation == kMarks) return take_marks(r);
        if (r.operation == kPassed) return take_passed(r);
        if (r.operation == kForget) return forget_passed();
        validate(r);
        switch (r.operation) {
            case kDraw: draw(r); break;
            case kUpload: upload(r); break;
            case kFill: fill(r); break;
            case kRead: read(r); break;
            case kCopy: copy(r); break;
            default: throw Refused{kLimit};
        }
    }
    static VkBufferImageCopy region(const DrawRequest& r) {
        const uint32_t* a = r.region;
        VkBufferImageCopy copy{};
        copy.imageSubresource = {is_depth(r.format) ? VK_IMAGE_ASPECT_DEPTH_BIT : VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
        copy.imageOffset = {int32_t(a[0]), int32_t(a[1]), 0};
        copy.imageExtent = {a[2] - a[0], a[3] - a[1], 1};
        return copy;
    }
    // Stencils are copied apart from depths, as bytes behind the words.
    static std::vector<VkBufferImageCopy> regions(const DrawRequest& r, VkDeviceSize offset) {
        std::vector<VkBufferImageCopy> out(1, region(r));
        out[0].bufferOffset = offset;
        if (r.format == kPacked) {
            out.push_back(out[0]);
            out[1].bufferOffset = offset + padded(r.pixels_length);
            out[1].imageSubresource.aspectMask = VK_IMAGE_ASPECT_STENCIL_BIT;
        }
        return out;
    }
    static VkDeviceSize staged(const DrawRequest& r) { return padded(r.pixels_length) + (r.format == kPacked ? padded(r.pixels_length / 4) : 0); }
    void upload(const DrawRequest& r) {
        Target& out = target(r.target, r.format, r.size[0], r.size[1]);
        Frame& f = record(staged(r));
        end_pass();
        const auto copies = regions(r, place(f, r.pixels, r.pixels_length));
        if (r.format == kPacked) {
            f.used += padded(r.pixels_length / 4);
            uint8_t* const stencils = f.arena.map + copies[1].bufferOffset;
            for (uint64_t i = 0; i < r.pixels_length; i += 4) {
                uint32_t word;
                std::memcpy(&word, r.pixels + i, 4);
                stencils[i / 4] = uint8_t(word >> 24);
            }
        }
        out.version = ++clock;
        transition(out, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL);
        vkCmdCopyBufferToImage(cb, f.arena.buffer, out.image.image, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, uint32_t(copies.size()), copies.data());
    }
    // The clear value that stores exactly the bits of this texel, if it is
    // certain that there is one: not for numbers that a conversion may round
    // and floats that it may flush or change.
    static bool clear_value(const DrawRequest& r, VkClearValue& out) {
        const uint8_t* p = r.pixels;
        const auto word = [&](uint32_t at, uint32_t bytes) { uint32_t w = 0; std::memcpy(&w, p + at, bytes); return w; };
        // A float with this many bits for its exponent and mantissa.
        const auto number = [](uint32_t bits, uint32_t mantissa, uint32_t exponents, float& value) {
            const uint32_t exponent = bits >> mantissa, top = (1u << exponents) - 1;
            value = 0;
            if (!bits) return true;
            if (exponent == 0 || exponent >= top) return false; // Also a sign.
            value = std::ldexp(1.f + float(bits & ((1u << mantissa) - 1)) / float(1u << mantissa), int(exponent) - int(top >> 1));
            return true;
        };
        float* c = out.color.float32;
        c[0] = c[1] = c[2] = 0; c[3] = 1;
        switch (r.format) {
            case 0: case 1: case 2: for (uint32_t i = 0; i < kFormats[r.format].bytes; ++i) c[i] = float(p[i]) / 255.f; return true;
            case 3:
                for (uint32_t i = 0; i < 4; ++i) { if (i < 3 && p[i] && p[i] != 255) return false; c[i] = float(p[i]) / 255.f; }
                return true;
            case 4: for (uint32_t i = 0; i < 4; ++i) c[i < 3 ? 2 - i : 3] = float(p[i]) / 255.f; return true;
            case 5: for (uint32_t i = 0; i < 4; ++i) c[i] = float(word(0, 4) >> 10 * i & (i < 3 ? 1023 : 3)) / (i < 3 ? 1023.f : 3.f); return true;
            case 6: return number(word(0, 4) & 2047, 6, 5, c[0]) && number(word(0, 4) >> 11 & 2047, 6, 5, c[1]) && number(word(0, 4) >> 22, 5, 5, c[2]);
            case 7: case 8: case 9:
                for (uint32_t i = 0; i < kFormats[r.format].bytes / 2; ++i) if (!number(word(2 * i, 2), 10, 5, c[i])) return false;
                return true;
            case 10: case 11: case 12:
                for (uint32_t i = 0; i < kFormats[r.format].bytes / 4; ++i) if (!number(word(4 * i, 4), 23, 8, c[i])) return false;
                return true;
            case kPacked: {
                const uint32_t depth = word(0, 4) & 0xffffff;
                if (r.depth_write && depth && depth != 0xffffff) return false;
                out.depthStencil = {depth ? 1.f : 0.f, p[3]};
                return true;
            }
            default: {
                float depth = 0;
                if (!number(word(0, 4), 23, 8, depth) || depth > 1) return false;
                out.depthStencil = {depth, 0};
                return true;
            }
        }
    }
    bool clear(const DrawRequest& r) {
        VkClearValue value{};
        const uint32_t* a = r.region;
        if (a[0] || a[1] || a[2] != r.size[0] || a[3] != r.size[1] || !clear_value(r, value)) return false;
        Target& out = target(r.target, r.format, r.size[0], r.size[1]);
        record(0);
        end_pass();
        out.version = ++clock;
        transition(out, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL);
        VkImageSubresourceRange range{aspect(r.format), 0, 1, 0, 1};
        if (!is_depth(r.format)) {
            vkCmdClearColorImage(cb, out.image.image, out.layout, &value.color, 1, &range);
            return true;
        }
        if (r.format == kPacked) range.aspectMask = (r.depth_write ? VK_IMAGE_ASPECT_DEPTH_BIT : 0) | (r.stencil ? VK_IMAGE_ASPECT_STENCIL_BIT : 0);
        vkCmdClearDepthStencilImage(cb, out.image.image, out.layout, &value.depthStencil, 1, &range);
        return true;
    }
    // Copies one small tile everywhere. Unlike a clear value, texels are never
    // converted, so the bits are those of the guest for every format.
    void fill(const DrawRequest& r) {
        if (r.format == kPacked && !r.depth_write && !r.stencil) throw Refused{kLimit};
        if (clear(r)) return;
        const uint32_t* a = r.region;
        const uint32_t w = std::min(a[2] - a[0], 256u), h = std::min(a[3] - a[1], 64u);
        const uint64_t texels = uint64_t(w) * h, bytes = texels * r.pixels_length;
        const bool packed = r.format == kPacked;
        Target& out = target(r.target, r.format, r.size[0], r.size[1]);
        Frame& f = record(padded(bytes) + (packed ? padded(texels) : 0));
        end_pass();
        const VkDeviceSize words = f.used, stencils = words + padded(bytes);
        for (uint64_t i = 0; i < bytes; i += r.pixels_length) std::memcpy(f.arena.map + words + i, r.pixels, r.pixels_length);
        f.used += padded(bytes);
        if (packed) {
            std::memset(f.arena.map + stencils, r.pixels[3], texels);
            f.used += padded(texels);
        }
        std::vector<VkBufferImageCopy> copies;
        for (uint32_t y = a[1]; y < a[3]; y += h) {
            for (uint32_t x = a[0]; x < a[2]; x += w) {
                VkBufferImageCopy copy = region(r);
                copy.bufferOffset = words;
                copy.bufferRowLength = w; copy.bufferImageHeight = h;
                copy.imageOffset = {int32_t(x), int32_t(y), 0};
                copy.imageExtent = {std::min(w, a[2] - x), std::min(h, a[3] - y), 1};
                if (!packed || r.depth_write) copies.push_back(copy);
                if (!packed || !r.stencil) continue;
                copy.bufferOffset = stencils;
                copy.imageSubresource.aspectMask = VK_IMAGE_ASPECT_STENCIL_BIT;
                copies.push_back(copy);
            }
        }
        out.version = ++clock;
        transition(out, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL);
        vkCmdCopyBufferToImage(cb, f.arena.buffer, out.image.image, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, uint32_t(copies.size()), copies.data());
    }
    void copy(const DrawRequest& r) {
        Target& out = target(r.target, r.format, r.size[0], r.size[1]);
        Target& from = targets.at(r.others[0]);
        record(0);
        end_pass();
        transition(from, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL);
        out.version = ++clock;
        transition(out, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL);
        VkImageCopy part{};
        part.srcSubresource = {aspect(r.format), 0, 0, 1}; part.dstSubresource = part.srcSubresource;
        part.srcOffset = {int32_t(r.region[0]), int32_t(r.region[1]), 0}; part.dstOffset = part.srcOffset;
        part.extent = {r.region[2] - r.region[0], r.region[3] - r.region[1], 1};
        vkCmdCopyImage(cb, from.image.image, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, out.image.image, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1, &part);
    }
    void read(DrawRequest& r) {
        Target& from = target(r.target, r.format, r.size[0], r.size[1]);
        // No commands in flight use it: every read waits for its own.
        reserve(readback, staged(r), VK_BUFFER_USAGE_TRANSFER_DST_BIT, VK_MEMORY_PROPERTY_HOST_CACHED_BIT);
        record(0);
        end_pass();
        transition(from, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL);
        const auto copies = regions(r, 0);
        vkCmdCopyImageToBuffer(cb, from.image.image, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, readback.buffer, uint32_t(copies.size()), copies.data());
        auto host = info<VkMemoryBarrier>(VK_STRUCTURE_TYPE_MEMORY_BARRIER);
        host.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT; host.dstAccessMask = VK_ACCESS_HOST_READ_BIT;
        vkCmdPipelineBarrier(cb, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_HOST_BIT, 0, 1, &host, 0, nullptr, 0, nullptr);
        wait(submit());
        if (r.format != kPacked) { std::memcpy(r.pixels, readback.map, r.pixels_length); return; }
        const uint8_t* const stencils = readback.map + copies[1].bufferOffset;
        for (uint64_t i = 0; i < r.pixels_length; i += 4) {
            uint32_t word;
            std::memcpy(&word, readback.map + i, 4);
            // The other bits of a copied depth have no value.
            word = (word & 0xffffff) | uint32_t(stencils[i / 4]) << 24;
            std::memcpy(r.pixels + i, &word, 4);
        }
    }
    void take_marks(DrawRequest& r) {
        if (r.pixels_length != kMarkBytes) throw Refused{kLimit};
        if (!marks.map) { std::memset(r.pixels, 0, kMarkBytes); return; }
        record(0);
        end_pass();
        // Everything submitted before is done with the fence of this frame.
        auto host = info<VkMemoryBarrier>(VK_STRUCTURE_TYPE_MEMORY_BARRIER);
        host.srcAccessMask = VK_ACCESS_SHADER_WRITE_BIT; host.dstAccessMask = VK_ACCESS_HOST_READ_BIT | VK_ACCESS_HOST_WRITE_BIT;
        vkCmdPipelineBarrier(cb, VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT, VK_PIPELINE_STAGE_HOST_BIT, 0, 1, &host, 0, nullptr, 0, nullptr);
        wait(submit());
        std::memcpy(r.pixels, marks.map, kMarkBytes);
        std::memset(marks.map, 0, kMarkBytes);
    }
    void draw(DrawRequest& r) {
        if (r.marks && !marks.map) {
            reserve(marks, kMarkBytes, VK_BUFFER_USAGE_STORAGE_BUFFER_BIT, VK_MEMORY_PROPERTY_HOST_CACHED_BIT);
            std::memset(marks.map, 0, kMarkBytes);
        }
        Program* made = nullptr;
        VkPipeline pipe{};
        // Code the driver refuses says nothing about other programs.
        try { made = &program(r); pipe = pipeline(*made, r); }
        catch (const std::exception& e) { DRAW_LOGE("Guest program refused: %s", e.what()); throw Refused{kProgram}; }
        Program& p = *made;
        Outputs ids{r.target};
        std::copy(r.others, r.others + r.other_count, ids.begin() + 1);
        ids[kOutputs] = r.depth;
        std::vector<Target*> out;
        for (uint32_t i = 0; i < colors(r); ++i) out.push_back(&target(ids[i], formats(r)[i], r.size[0], r.size[1]));
        if (r.depth) out.push_back(&target(r.depth, r.depth_format, r.depth_size[0], r.depth_size[1]));
        const VkDeviceSize vertex_bytes = VkDeviceSize{r.vertex_count} * (r.varyings + 1) * 16;
        // Sizes first: the frame must not change once it holds part of the draw.
        const VkDeviceSize index_bytes = VkDeviceSize{r.index_count} * 4;
        VkDeviceSize need = padded(vertex_bytes) + padded(index_bytes);
        for (uint32_t i = 0; i < r.bank_count; ++i) need += padded(r.banks[i].length);
        // Work that cannot be recorded inside a render pass.
        bool outside = !r.load || r.storage_count > 0;
        for (const Target* t : out) outside |= t->layout != attached(t->format);
        for (uint32_t i = 0; i < r.texture_count; ++i) {
            const auto& t = r.textures[i];
            const bool early = by_vertices(r, i);
            if (t.resident) {
                if (is_copied(t, ids)) {
                    const Stack* from = stacked(t);
                    if (!from) need += stencil_bytes(t);
                    outside |= !from || (early && !from->early);
                    continue;
                }
                const Target& from = targets.at(t.lengths[0]);
                outside |= from.layout != VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL || (early && !from.early);
                continue;
            }
            const auto known = textures.find(t.key);
            if (known != textures.end()) { outside |= early && !known->second.early; continue; }
            outside = true;
            for (uint32_t n = 0; n < blobs(t); ++n) need += padded(t.lengths[n]);
        }
        Frame& f = record(need);
        const uint32_t* a = r.region;
        const auto& o = open_region;
        if (outside || open_target != ids || a[0] < o[0] || a[1] < o[1] || a[2] > o[2] || a[3] > o[3]) end_pass();
        ++f.draws;
        VkDescriptorSet sets[3]{};
        const uint32_t set_count = r.storage_count || r.marks ? 3u : 2u;
        auto di = info<VkDescriptorSetAllocateInfo>(VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO);
        di.descriptorPool = f.descriptors; di.descriptorSetCount = set_count; di.pSetLayouts = p.sets;
        check(vkAllocateDescriptorSets(device, &di, sets), "descriptor sets");
        std::vector<VkDescriptorBufferInfo> buffers(r.bank_count);
        std::vector<VkDescriptorImageInfo> images(r.texture_count);
        std::vector<VkDescriptorImageInfo> storage_infos(r.storage_count);
        std::vector<StorageArray*> bound_storage;
        std::vector<VkWriteDescriptorSet> writes;
        const auto write = [&](int set, uint32_t binding, VkDescriptorType type) -> VkWriteDescriptorSet& {
            auto w = info<VkWriteDescriptorSet>(VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET);
            w.dstSet = sets[set]; w.dstBinding = binding; w.descriptorCount = 1; w.descriptorType = type;
            writes.push_back(w); return writes.back();
        };
        const VkDeviceSize vertices = place(f, r.vertices, vertex_bytes);
        const VkDeviceSize indices = place(f, r.indices, index_bytes);
        for (uint32_t i = 0; i < r.bank_count; ++i) {
            buffers[i] = {f.arena.buffer, place(f, r.banks[i].bytes, r.banks[i].length), kBankBytes};
            write(0, i, VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER).pBufferInfo = &buffers[i];
        }
        // These read targets, so they come before targets are bound.
        for (uint32_t i = 0; i < r.texture_count; ++i) {
            const auto& t = r.textures[i];
            if (t.resident && is_copied(t, ids) && !stacked(t)) stack(t, f);
        }
        for (uint32_t i = 0; i < r.texture_count; ++i) {
            const auto& t = r.textures[i];
            if (t.resident && !is_copied(t, ids)) transition(targets.at(t.lengths[0]), VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL);
            images[i] = {sampler(t), texture(t, ids, f), VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL};
            if (by_vertices(r, i)) {
                if (!t.resident) show_vertices(textures.at(t.key), VK_IMAGE_ASPECT_COLOR_BIT);
                else if (is_copied(t, ids)) show_vertices(*stacked(t), aspect(t.format));
                else show_vertices(targets.at(t.lengths[0]), aspect(t.format));
            }
            write(1, i, VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER).pImageInfo = &images[i];
        }
        for (uint32_t i = 0; i < r.storage_count; ++i) {
            const auto& s = r.storage[i];
            auto it = std::find_if(storage_arrays.begin(), storage_arrays.end(), [&](const StorageArray& sa) {
                return sa.width == s.size[0] && sa.height == s.size[1] && sa.layers == s.layer_count &&
                    std::find(bound_storage.begin(), bound_storage.end(), &sa) == bound_storage.end();
            });
            if (it == storage_arrays.end()) {
                StorageArray made;
                made.format = 10; made.width = s.size[0]; made.height = s.size[1]; made.layers = s.layer_count;
                try {
                    create(made.image, VK_FORMAT_R32_UINT, s.size[0], s.size[1], 1, s.layer_count,
                        VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT);
                    auto vi = info<VkImageViewCreateInfo>(VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO);
                    vi.image = made.image.image; vi.viewType = VK_IMAGE_VIEW_TYPE_2D_ARRAY; vi.format = VK_FORMAT_R32_UINT;
                    vi.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, s.layer_count};
                    check(vkCreateImageView(device, &vi, nullptr, &made.image.view), "storage view");
                } catch (...) { drop(made.image); throw; }
                storage_arrays.push_back(std::move(made));
                it = storage_arrays.end() - 1;
            }
            StorageArray& sa = *it;
            transition(sa, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL);
            for (uint32_t l = 0; l < s.layer_count; ++l) {
                Target& from = targets.at(s.layers[l]);
                transition(from, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL);
                VkImageCopy c{};
                c.srcSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1}; c.dstSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, l, 1};
                c.extent = {s.size[0], s.size[1], 1};
                vkCmdCopyImage(cb, from.image.image, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, sa.image.image, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1, &c);
            }
            transition(sa, VK_IMAGE_LAYOUT_GENERAL);
            storage_infos[i] = {{}, sa.image.view, VK_IMAGE_LAYOUT_GENERAL};
            write(2, i, VK_DESCRIPTOR_TYPE_STORAGE_IMAGE).pImageInfo = &storage_infos[i];
            bound_storage.push_back(&sa);
        }
        const VkDescriptorBufferInfo mark_info{marks.buffer, 0, kMarkBytes};
        if (r.marks) write(2, kMarkBinding, VK_DESCRIPTOR_TYPE_STORAGE_BUFFER).pBufferInfo = &mark_info;
        vkUpdateDescriptorSets(device, uint32_t(writes.size()), writes.data(), 0, nullptr);
        for (Target* t : out) t->version = ++clock;
        if (!open_pass) {
            for (Target* t : out) transition(*t, attached(t->format));
            auto ri = info<VkRenderPassBeginInfo>(VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO);
            ri.renderPass = pass(formats(r), r.load, colors(r), depth_key(r)); ri.framebuffer = framebuffer(r, ids);
            ri.renderArea = {{int32_t(a[0]), int32_t(a[1])}, {a[2] - a[0], a[3] - a[1]}};
            vkCmdBeginRenderPass(cb, &ri, VK_SUBPASS_CONTENTS_INLINE);
            open_pass = true;
            open_target = ids;
            open_region = {a[0], a[1], a[2], a[3]};
        }
        vkCmdBindPipeline(cb, VK_PIPELINE_BIND_POINT_GRAPHICS, pipe);
        const VkViewport viewport{0, 0, float(r.size[0]), float(r.size[1]), 0, 1};
        vkCmdSetViewport(cb, 0, 1, &viewport);
        uint32_t s[4]{std::max(a[0], r.scissor[0]), std::max(a[1], r.scissor[1]), std::min(a[2], r.scissor[2]), std::min(a[3], r.scissor[3])};
        const VkRect2D scissor{{int32_t(s[0]), int32_t(s[1])}, {s[2] > s[0] ? s[2] - s[0] : 0, s[3] > s[1] ? s[3] - s[1] : 0}};
        vkCmdSetScissor(cb, 0, 1, &scissor);
        vkCmdSetStencilReference(cb, VK_STENCIL_FACE_FRONT_AND_BACK, r.stencil_reference);
        vkCmdBindDescriptorSets(cb, VK_PIPELINE_BIND_POINT_GRAPHICS, p.layout, 0, set_count, sets, 0, nullptr);
        vkCmdBindVertexBuffers(cb, 0, 1, &f.arena.buffer, &vertices);
        const uint32_t slot = first_query(f) + f.queries;
        if (r.count) vkCmdBeginQuery(cb, query, slot, VK_QUERY_CONTROL_PRECISE_BIT);
        if (r.raw) {
            vkCmdBindIndexBuffer(cb, f.arena.buffer, indices, VK_INDEX_TYPE_UINT32);
            vkCmdDrawIndexed(cb, r.index_count, 1, 0, 0, 0);
        } else {
            vkCmdDraw(cb, r.vertex_count, 1, 0, 0);
        }
        if (r.count) { vkCmdEndQuery(cb, query, slot); ++f.queries; ++f.counted; }
        if (r.storage_count) {
            end_pass();
            for (uint32_t i = 0; i < r.storage_count; ++i) {
                const auto& s = r.storage[i];
                StorageArray& sa = *bound_storage[i];
                transition(sa, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL);
                for (uint32_t l = 0; l < s.layer_count; ++l) {
                    Target& dst = targets.at(s.layers[l]);
                    transition(dst, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL);
                    VkImageCopy c{};
                    c.srcSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, l, 1}; c.dstSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
                    c.extent = {s.size[0], s.size[1], 1};
                    vkCmdCopyImage(cb, sa.image.image, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, dst.image.image, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1, &c);
                    dst.version = ++clock;
                }
            }
        }
    }
};

thread_local std::unique_ptr<Device> draw_device;
thread_local bool draw_device_failed = false;
} // namespace

extern "C" uint32_t emulator_draw_device_run(DrawRequest* request) {
    if (!request || draw_device_failed) return kError;
    try {
        if (!draw_device) draw_device = std::make_unique<Device>();
        draw_device->run(*request);
        return 0;
    } catch (const Refused& refused) {
        return refused.code;
    } catch (const std::exception& e) {
        DRAW_LOGE("Guest draw failed: %s", e.what());
        // Without a device every later call would only repeat the attempt.
        // An existing one may have commands that never ran, so it starts over.
        if (!draw_device) draw_device_failed = true;
        draw_device.reset();
        return kError;
    } catch (...) {
        draw_device.reset();
        return kError;
    }
}
void draw_device_cache_file(const char* path) { cache_file = path; }
void draw_device_close() { draw_device.reset(); draw_device_failed = false; }
