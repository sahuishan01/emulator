// Decodes BC7 blocks with the host Vulkan driver, for comparison with
// crates/texture/src/bc7.rs. Not part of the emulator.
//   gcc bc7_ref.c -lvulkan -o bc7_ref && ./bc7_ref DIR
// Reads DIR/blocks.bin and writes DIR/texels.bin: 64 bytes for each block.
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <vulkan/vulkan.h>
#define CHECK(x) do { VkResult result_ = (x); if (result_) { fprintf(stderr, "%s: %d\n", #x, result_); exit(1); } } while (0)
#define COLUMNS 64u
static VkPhysicalDevice gpu;
static VkDevice device;
static uint32_t memory_type(uint32_t bits, VkMemoryPropertyFlags want) {
    VkPhysicalDeviceMemoryProperties p;
    vkGetPhysicalDeviceMemoryProperties(gpu, &p);
    for (uint32_t i = 0; i < p.memoryTypeCount; i++)
        if (bits >> i & 1 && (p.memoryTypes[i].propertyFlags & want) == want) return i;
    fprintf(stderr, "no memory type\n");
    exit(1);
}
static VkDeviceMemory allocate(VkMemoryRequirements r, VkMemoryPropertyFlags want) {
    VkMemoryAllocateInfo info = {VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, 0, r.size, memory_type(r.memoryTypeBits, want)};
    VkDeviceMemory memory;
    CHECK(vkAllocateMemory(device, &info, 0, &memory));
    return memory;
}
static VkBuffer buffer(VkDeviceSize size, void **map) {
    VkBufferCreateInfo info = {VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO, .size = size,
        .usage = VK_BUFFER_USAGE_TRANSFER_SRC_BIT | VK_BUFFER_USAGE_TRANSFER_DST_BIT};
    VkBuffer b;
    CHECK(vkCreateBuffer(device, &info, 0, &b));
    VkMemoryRequirements r;
    vkGetBufferMemoryRequirements(device, b, &r);
    VkDeviceMemory m = allocate(r, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
    CHECK(vkBindBufferMemory(device, b, m, 0));
    CHECK(vkMapMemory(device, m, 0, size, 0, map));
    return b;
}
static VkImage image(VkFormat format, uint32_t w, uint32_t h, VkImageUsageFlags usage) {
    VkImageCreateInfo info = {VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO, .imageType = VK_IMAGE_TYPE_2D,
        .format = format, .extent = {w, h, 1}, .mipLevels = 1, .arrayLayers = 1, .samples = 1, .usage = usage};
    VkImage i;
    CHECK(vkCreateImage(device, &info, 0, &i));
    VkMemoryRequirements r;
    vkGetImageMemoryRequirements(device, i, &r);
    CHECK(vkBindImageMemory(device, i, allocate(r, 0), 0));
    return i;
}
static void to_general(VkCommandBuffer c, VkImage i) {
    VkImageMemoryBarrier b = {VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
        .dstAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT, .newLayout = VK_IMAGE_LAYOUT_GENERAL,
        .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED, .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
        .image = i, .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1}};
    vkCmdPipelineBarrier(c, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0, 0, 0, 0, 1, &b);
}
static void wait_writes(VkCommandBuffer c) {
    VkMemoryBarrier b = {VK_STRUCTURE_TYPE_MEMORY_BARRIER, 0, VK_ACCESS_TRANSFER_WRITE_BIT,
        VK_ACCESS_TRANSFER_READ_BIT | VK_ACCESS_HOST_READ_BIT};
    vkCmdPipelineBarrier(c, VK_PIPELINE_STAGE_TRANSFER_BIT,
        VK_PIPELINE_STAGE_TRANSFER_BIT | VK_PIPELINE_STAGE_HOST_BIT, 0, 1, &b, 0, 0, 0, 0);
}
int main(int argc, char **argv) {
    if (argc != 2) return 2;
    char path[4096];
    snprintf(path, sizeof path, "%s/blocks.bin", argv[1]);
    FILE *f = fopen(path, "rb");
    if (!f) return 2;
    fseek(f, 0, SEEK_END);
    size_t bytes = ftell(f), count = bytes / 16;
    rewind(f);
    if (!count || count % COLUMNS) return 2;
    uint32_t w = COLUMNS * 4, h = count / COLUMNS * 4;

    VkInstanceCreateInfo ii = {VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO};
    VkInstance instance;
    CHECK(vkCreateInstance(&ii, 0, &instance));
    uint32_t n = 1;
    if (vkEnumeratePhysicalDevices(instance, &n, &gpu) < 0 || !n) return 1;
    VkPhysicalDeviceProperties props;
    vkGetPhysicalDeviceProperties(gpu, &props);
    float priority = 1;
    VkDeviceQueueCreateInfo qi = {VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, .queueCount = 1, .pQueuePriorities = &priority};
    VkPhysicalDeviceFeatures features = {.textureCompressionBC = VK_TRUE};
    VkDeviceCreateInfo di = {VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO, .queueCreateInfoCount = 1,
        .pQueueCreateInfos = &qi, .pEnabledFeatures = &features};
    CHECK(vkCreateDevice(gpu, &di, 0, &device));
    VkQueue queue;
    vkGetDeviceQueue(device, 0, 0, &queue);

    void *in, *out;
    VkBuffer source = buffer(bytes, &in), result = buffer((VkDeviceSize)w * h * 4, &out);
    if (fread(in, 1, bytes, f) != bytes) return 1;
    fclose(f);
    VkImage packed = image(VK_FORMAT_BC7_UNORM_BLOCK, w, h, VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT);
    VkImage plain = image(VK_FORMAT_R8G8B8A8_UNORM, w, h, VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT);

    VkCommandPoolCreateInfo pi = {VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO};
    VkCommandPool pool;
    CHECK(vkCreateCommandPool(device, &pi, 0, &pool));
    VkCommandBufferAllocateInfo ai = {VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO, 0, pool, 0, 1};
    VkCommandBuffer c;
    CHECK(vkAllocateCommandBuffers(device, &ai, &c));
    VkCommandBufferBeginInfo bi = {VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};
    CHECK(vkBeginCommandBuffer(c, &bi));
    VkImageSubresourceLayers layer = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
    VkBufferImageCopy copy = {.imageSubresource = layer, .imageExtent = {w, h, 1}};
    to_general(c, packed);
    to_general(c, plain);
    vkCmdCopyBufferToImage(c, source, packed, VK_IMAGE_LAYOUT_GENERAL, 1, &copy);
    wait_writes(c);
    VkImageBlit blit = {layer, {{0, 0, 0}, {w, h, 1}}, layer, {{0, 0, 0}, {w, h, 1}}};
    vkCmdBlitImage(c, packed, VK_IMAGE_LAYOUT_GENERAL, plain, VK_IMAGE_LAYOUT_GENERAL, 1, &blit, VK_FILTER_NEAREST);
    wait_writes(c);
    vkCmdCopyImageToBuffer(c, plain, VK_IMAGE_LAYOUT_GENERAL, result, 1, &copy);
    wait_writes(c);
    CHECK(vkEndCommandBuffer(c));
    VkSubmitInfo si = {VK_STRUCTURE_TYPE_SUBMIT_INFO, .commandBufferCount = 1, .pCommandBuffers = &c};
    CHECK(vkQueueSubmit(queue, 1, &si, 0));
    CHECK(vkQueueWaitIdle(queue));

    snprintf(path, sizeof path, "%s/texels.bin", argv[1]);
    f = fopen(path, "wb");
    if (!f) return 1;
    for (size_t i = 0; i < count; i++)
        for (int y = 0; y < 4; y++)
            fwrite((char *)out + ((i / COLUMNS * 4 + y) * w + i % COLUMNS * 4) * 4, 4, 4, f);
    if (fclose(f)) return 1;
    printf("%s: %zu blocks\n", props.deviceName, count);
    return 0;
}
