#pragma once
#include <cstddef>
#include <cstdint>

struct EngineReport {
    std::uint32_t abi_version;
    std::uint32_t length;
    std::uint8_t bytes[16384];
};
static_assert(sizeof(EngineReport) == 16392 && alignof(EngineReport) == 4);
static_assert(offsetof(EngineReport, bytes) == 8);
extern "C" EngineReport emulator_run_reference_guests_v2();
extern "C" EngineReport emulator_run_gpu_core_checks_v2();
extern "C" EngineReport emulator_run_nv_checks_v2();

struct ClearOp {
    std::uint32_t address_upper, address_lower, width, height, pitch, format;
    std::uint32_t rect[4], color[4], mask;
};
struct ClearReplay {
    std::uint32_t abi_version, status, operation_count, image_bytes;
    ClearOp operations[8];
    std::uint8_t pixels[512];
    char error[256];
};
static_assert(sizeof(ClearOp) == 60 && alignof(ClearOp) == 4);
static_assert(sizeof(ClearReplay) == 1264 && alignof(ClearReplay) == 4);
static_assert(offsetof(ClearReplay, operations) == 16);
static_assert(offsetof(ClearReplay, pixels) == 496);
static_assert(offsetof(ClearReplay, error) == 1008);
extern "C" ClearReplay emulator_guest_clear_replay_v1(std::uint32_t index);

extern "C" EngineReport emulator_run_shader_checks_v2();
struct ShaderDraw {
    std::uint32_t abi_version, status, vertex_words, fragment_words;
    std::uint32_t vertex[2048], fragment[2048], vertices[24];
    std::uint8_t pixels[512];
    char error[256];
};
static_assert(sizeof(ShaderDraw)==17264 && alignof(ShaderDraw)==4);
static_assert(offsetof(ShaderDraw,vertex)==16 && offsetof(ShaderDraw,fragment)==8208);
static_assert(offsetof(ShaderDraw,vertices)==16400 && offsetof(ShaderDraw,pixels)==16496);
static_assert(offsetof(ShaderDraw,error)==17008);
extern "C" ShaderDraw emulator_shader_draw_v1(std::uint32_t index);

struct GuestDrawOp {
    std::uint32_t address_upper,address_lower,width,height,pitch,format,rect[4],mask,vertex_count,vertex_words,fragment_words;
    std::uint32_t vertex[2048],fragment[2048],vertices[24];
};
struct GuestDrawReplay {
    std::uint32_t abi_version,status,draw_count,image_bytes;
    ClearOp background;
    GuestDrawOp draws[3];
    std::uint8_t pixels[512];
    char error[256];
};
static_assert(sizeof(GuestDrawOp)==16536 && alignof(GuestDrawOp)==4);
static_assert(offsetof(GuestDrawOp,vertex)==56 && offsetof(GuestDrawOp,fragment)==8248 && offsetof(GuestDrawOp,vertices)==16440);
static_assert(sizeof(GuestDrawReplay)==50452 && alignof(GuestDrawReplay)==4);
static_assert(offsetof(GuestDrawReplay,draws)==76 && offsetof(GuestDrawReplay,pixels)==49684 && offsetof(GuestDrawReplay,error)==50196);
extern "C" GuestDrawReplay emulator_guest_draw_replay_v1(std::uint32_t index);
struct DepthReplay {
    GuestDrawReplay color;
    std::uint32_t initial[128],expected[128],functions[3],writes[3];
};
static_assert(sizeof(DepthReplay)==51500 && alignof(DepthReplay)==4);
static_assert(offsetof(DepthReplay,initial)==50452 && offsetof(DepthReplay,expected)==50964);
extern "C" DepthReplay emulator_depth_replay_v1(std::uint32_t index);
struct DepthClearOp { std::uint32_t rect[4],value,before_draw; };
struct DepthClearReplay { DepthReplay scene;std::uint32_t original[128],count;DepthClearOp clears[4]; };
static_assert(sizeof(DepthClearOp)==24 && sizeof(DepthClearReplay)==52112 && alignof(DepthClearReplay)==4);
static_assert(offsetof(DepthClearReplay,original)==51500 && offsetof(DepthClearReplay,clears)==52016);
extern "C" DepthClearReplay emulator_depth_clear_replay_v1(std::uint32_t index);

struct TexturedDraw {
    GuestDrawOp draw;
    std::uint32_t varyings[24], texture_width, texture_height, texture_bytes;
    std::uint8_t texture[16384];
};
struct TextureReplay {
    std::uint32_t abi_version,status,draw_count,image_bytes;
    ClearOp background;
    TexturedDraw draws[3];
    std::uint8_t pixels[512];
    char error[256];
};
static_assert(sizeof(TexturedDraw)==33028 && alignof(TexturedDraw)==4 && offsetof(TexturedDraw,varyings)==16536 && offsetof(TexturedDraw,texture)==16644);
static_assert(sizeof(TextureReplay)==99928 && alignof(TextureReplay)==4 && offsetof(TextureReplay,draws)==76 && offsetof(TextureReplay,pixels)==99160 && offsetof(TextureReplay,error)==99672);
extern "C" TextureReplay emulator_texture_replay_v1(std::uint32_t index);
extern "C" TextureReplay emulator_texture_normalized_replay_v1(std::uint32_t index);
extern "C" TextureReplay emulator_texture_storage_replay_v1(std::uint32_t index);
struct IndexedDraw {
    TexturedDraw textured;
    std::uint32_t index_count,element_bytes;
    std::int32_t base_vertex;
    std::uint32_t indices[96];
};
struct IndexedReplay {
    std::uint32_t abi_version,status,draw_count,image_bytes;
    ClearOp background;
    IndexedDraw draws[3];
    std::uint8_t pixels[512];
    char error[256];
};
static_assert(sizeof(IndexedDraw)==33424 && alignof(IndexedDraw)==4 && offsetof(IndexedDraw,indices)==33040);
static_assert(sizeof(IndexedReplay)==101116 && alignof(IndexedReplay)==4 && offsetof(IndexedReplay,draws)==76 && offsetof(IndexedReplay,pixels)==100348 && offsetof(IndexedReplay,error)==100860);
extern "C" IndexedReplay emulator_indexed_replay_v1(std::uint32_t index);

struct LiveDraw {
    std::uint32_t abi_version,status,draw_count,image_bytes;
    ClearOp background;
    GuestDrawOp draws[3];
    std::uint8_t pixels[16384];
};
struct DemoStatus {
    std::uint32_t abi_version,status,frame,score,misses,ball_x,ball_y,paddle_x,instructions_low,instructions_high;
    char error[256];
};
static_assert(sizeof(LiveDraw)==66068 && alignof(LiveDraw)==4 && offsetof(LiveDraw,pixels)==49684);
static_assert(sizeof(DemoStatus)==296 && alignof(DemoStatus)==4 && offsetof(DemoStatus,error)==40);
extern "C" DemoStatus emulator_demo_start_v1(std::uint32_t (*callback)(LiveDraw));
extern "C" DemoStatus emulator_demo_step_v1(std::uint32_t x,std::uint32_t reset);
extern "C" DemoStatus emulator_demo_stop_v1();

struct ProgramChunk { std::uint32_t length; std::uint8_t bytes[4096]; };
static_assert(sizeof(ProgramChunk)==4100 && alignof(ProgramChunk)==4 && offsetof(ProgramChunk,bytes)==4);
extern "C" std::uint32_t emulator_program_begin_v1(std::uint32_t bytes);
extern "C" std::uint32_t emulator_program_append_v1(ProgramChunk chunk);
extern "C" std::uint32_t emulator_program_open_file_v1(const char* path);
extern "C" EngineReport emulator_program_inspect_v1();
extern "C" EngineReport emulator_bench_v1();
extern "C" EngineReport emulator_program_start_v1();
// 1 = render a package with unconfirmed assumptions, named in its reports.
extern "C" EngineReport emulator_program_start_v2(std::uint32_t mode);
// Packages only: runs until the time, the budget, a queued frame or a state change.
extern "C" EngineReport emulator_program_run_v1(std::uint32_t budget, std::uint32_t max_millis);
// Packages only. Sticks -32767..32767, up/right positive; touch 0..65535 from
// the top left. 0 = accepted, 1 = refused without any change.
extern "C" std::uint32_t emulator_program_set_input_v1(std::uint32_t buttons, std::int32_t left_x, std::int32_t left_y, std::int32_t right_x, std::int32_t right_y, std::uint32_t touching, std::uint32_t touch_x, std::uint32_t touch_y);
// Packages only: the question of the guest's software keyboard, and the answer
// to question `id` as UTF-8. A null text closes the keyboard.
extern "C" EngineReport emulator_program_activity_v1();
extern "C" EngineReport emulator_program_keyboard_v1();
extern "C" EngineReport emulator_program_answer_keyboard_v1(std::uint64_t id, const std::uint8_t* text, std::uint32_t length);
extern "C" EngineReport emulator_drift_start_v1();
extern "C" EngineReport emulator_program_input_step_v1(std::uint32_t budget, std::uint32_t buttons);
extern "C" EngineReport emulator_program_step_v1(std::uint32_t budget);
extern "C" std::uint32_t emulator_program_close_v1();
// Packed RGBA (0) or BGRA (1). Return 0 after presentation, 1 on failure, 2 without a surface.
typedef std::uint32_t (*ProgramFrameCallback)(std::uint32_t width, std::uint32_t height, std::uint32_t format, const std::uint8_t* pixels, std::uint32_t len);
extern "C" std::uint32_t emulator_program_set_frame_callback_v1(ProgramFrameCallback callback);
