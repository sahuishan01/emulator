#include "gpu_lab.h"
#include "draw_device.h"
#include "host_probe.h"
#include <exception>
#include <cstddef>
#include <cstdint>
#include <jni.h>

#if defined(__ANDROID__)
#include <android/log.h>
#define LOG_TAG "Emulator"
#define LOGI(...) __android_log_print(ANDROID_LOG_INFO, LOG_TAG, __VA_ARGS__)
#define LOGW(...) __android_log_print(ANDROID_LOG_WARN, LOG_TAG, __VA_ARGS__)
#define LOGE(...) __android_log_print(ANDROID_LOG_ERROR, LOG_TAG, __VA_ARGS__)
#else
#define LOGI(...) ((void)0)
#define LOGW(...) ((void)0)
#define LOGE(...) ((void)0)
#endif

#include "engine_abi.h"

static jbyteArray copy_engine_report(JNIEnv* env, const EngineReport& report) {
    if (report.abi_version != 2 || report.length > sizeof(report.bytes)) {
        const auto type = env->FindClass("java/lang/RuntimeException");
        if (type) env->ThrowNew(type, "Invalid original engine report ABI");
        return nullptr;
    }
    const auto bytes = env->NewByteArray(static_cast<jsize>(report.length));
    if (bytes) env->SetByteArrayRegion(bytes, 0, static_cast<jsize>(report.length), reinterpret_cast<const jbyte*>(report.bytes));
    return bytes;
}

extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_Diagnostics_runEngineChecks(JNIEnv* env, jobject) {
    return copy_engine_report(env, emulator_run_reference_guests_v2());
}

extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_Diagnostics_runGpuCoreChecks(JNIEnv* env, jobject) {
    return copy_engine_report(env, emulator_run_gpu_core_checks_v2());
}

extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_Diagnostics_runGpuChecks(JNIEnv* env, jobject) {
    try {
        const auto report = run_gpu_checks();
        const auto bytes = env->NewByteArray(static_cast<jsize>(report.json.size()));
        if (bytes) env->SetByteArrayRegion(bytes, 0, static_cast<jsize>(report.json.size()), reinterpret_cast<const jbyte*>(report.json.data()));
        return bytes;
    } catch (const std::exception& error) {
        const auto type = env->FindClass("java/lang/RuntimeException");
        if (type) env->ThrowNew(type, error.what());
        return nullptr;
    }
}

extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_Diagnostics_runNvChecks(JNIEnv* env, jobject) {
    return copy_engine_report(env, emulator_run_nv_checks_v2());
}

extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_Diagnostics_runShaderChecks(JNIEnv* env, jobject) {
    return copy_engine_report(env, emulator_run_shader_checks_v2());
}

#include <android/native_window_jni.h>
static jbyteArray demo_bytes(JNIEnv* env,const std::string& text) {
    const auto bytes=env->NewByteArray(static_cast<jsize>(text.size()));
    if(bytes)env->SetByteArrayRegion(bytes,0,static_cast<jsize>(text.size()),reinterpret_cast<const jbyte*>(text.data()));
    return bytes;
}
extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_DemoActivity_startDemo(JNIEnv* env,jobject,jobject surface) {
    auto* window=ANativeWindow_fromSurface(env,surface);
    if(!window)return demo_bytes(env,"{\"running\":false,\"error\":\"Android surface unavailable\"}");
    const auto result=start_homebrew(window);ANativeWindow_release(window);return demo_bytes(env,result);
}
extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_DemoActivity_stepDemo(JNIEnv* env,jobject,jint x,jboolean reset) {
    return demo_bytes(env,step_homebrew(static_cast<uint32_t>(x),reset ? 1 : 0));
}
extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_DemoActivity_stopDemo(JNIEnv* env,jobject) {
    return demo_bytes(env,stop_homebrew());
}

#include <stdexcept>
static void upload_program(const char* path) {
    LOGI("upload_program: opening %s", path);
    (void)emulator_program_close_v1();
    if(emulator_program_open_file_v1(path) != 0) {
        LOGE("upload_program: failed to open file: %s", path);
        throw std::runtime_error("Could not open program file");
    }
    LOGI("upload_program: opened successfully: %s", path);
}
static jbyteArray open_program(JNIEnv* env,jstring path,bool inspect,bool experimental=false,bool device=false,bool native=false,bool checks=false) {
    const char* text=env->GetStringUTFChars(path,nullptr);
    if(!text)return nullptr;
    try {
        LOGI("open_program: %s (inspect=%d)", text, inspect ? 1 : 0);
        upload_program(text);env->ReleaseStringUTFChars(path,text);text=nullptr;
        // Closing the previous program removed the callback.
        if(device)(void)emulator_program_set_draw_callback_v1(emulator_draw_device_run);
        const auto result=inspect ? emulator_program_inspect_v1() : emulator_program_start_v2((experimental ? 1u : 0u) | (native ? 2u : 0u) | (checks ? 4u : 0u));
        if(inspect)(void)emulator_program_close_v1();
        LOGI("open_program: result length=%u bytes", result.length);
        if (result.length > 0 && result.length <= sizeof(result.bytes)) {
            LOGI("open_program: result=%.*s", (int)result.length, reinterpret_cast<const char*>(result.bytes));
        }
        return copy_engine_report(env,result);
    } catch(const std::exception& error) {
        LOGE("open_program: exception: %s", error.what());
        if(text)env->ReleaseStringUTFChars(path,text);
        (void)emulator_program_close_v1();const auto type=env->FindClass("java/lang/RuntimeException");
        if(type)env->ThrowNew(type,error.what());return nullptr;
    }
}
extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_NativePrograms_inspect(JNIEnv* env,jobject,jstring path) { return open_program(env,path,true); }
extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_NativePrograms_start(JNIEnv* env,jobject,jstring path,jboolean experimental,jboolean device,jboolean native,jboolean checks) { return open_program(env,path,false,experimental,device,native,checks); }
extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_NativePrograms_runPackage(JNIEnv* env,jobject,jint budget,jint millis) {
    return copy_engine_report(env,emulator_program_run_v1(static_cast<uint32_t>(budget),static_cast<uint32_t>(millis)));
}
extern "C" JNIEXPORT jboolean JNICALL
Java_com_algosculptor_emulator_gpulab_NativePrograms_setInput(JNIEnv*,jobject,jint buttons,jint left_x,jint left_y,jint right_x,jint right_y,jboolean touching,jint touch_x,jint touch_y) {
    return emulator_program_set_input_v1(static_cast<uint32_t>(buttons),left_x,left_y,right_x,right_y,touching ? 1u : 0u,static_cast<uint32_t>(touch_x),static_cast<uint32_t>(touch_y))==0 ? JNI_TRUE : JNI_FALSE;
}
extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_NativePrograms_activity(JNIEnv* env,jobject) {
    return copy_engine_report(env,emulator_program_activity_v1());
}
extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_NativePrograms_keyboard(JNIEnv* env,jobject) {
    return copy_engine_report(env,emulator_program_keyboard_v1());
}
extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_NativePrograms_answerKeyboard(JNIEnv* env,jobject,jlong id,jbyteArray text) {
    if(!text)return copy_engine_report(env,emulator_program_answer_keyboard_v1(static_cast<uint64_t>(id),nullptr,0));
    const auto length=env->GetArrayLength(text);
    // One spare byte keeps the pointer of an empty text non-null.
    std::string bytes(static_cast<size_t>(length)+1,'\0');
    env->GetByteArrayRegion(text,0,length,reinterpret_cast<jbyte*>(bytes.data()));
    if(env->ExceptionCheck())return nullptr;
    return copy_engine_report(env,emulator_program_answer_keyboard_v1(static_cast<uint64_t>(id),reinterpret_cast<const uint8_t*>(bytes.data()),static_cast<uint32_t>(length)));
}
extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_NativePrograms_startDrift(JNIEnv* env,jobject) {
    return copy_engine_report(env, emulator_drift_start_v1());
}
extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_NativePrograms_stepDrift(JNIEnv* env,jobject,jint buttons) {
    return copy_engine_report(env, emulator_program_input_step_v1(4096, static_cast<uint32_t>(buttons)));
}
extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_NativePrograms_step(JNIEnv* env,jobject,jint budget) { return copy_engine_report(env,emulator_program_step_v1(static_cast<uint32_t>(budget))); }
extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_NativePrograms_probeHost(JNIEnv* env,jobject) { return demo_bytes(env,probe_host()); }
extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_NativePrograms_bench(JNIEnv* env,jobject) { return copy_engine_report(env,emulator_bench_v1()); }
extern "C" JNIEXPORT void JNICALL
Java_com_algosculptor_emulator_gpulab_NativePrograms_setCacheFile(JNIEnv* env,jobject,jstring path) {
    const char* text=env->GetStringUTFChars(path,nullptr);
    if(!text)return;
    draw_device_cache_file(text);
    env->ReleaseStringUTFChars(path,text);
}
extern "C" JNIEXPORT void JNICALL
Java_com_algosculptor_emulator_gpulab_NativePrograms_setSurface(JNIEnv* env, jobject, jobject surface) {
    if (surface) {
        auto* window = ANativeWindow_fromSurface(env, surface);
        program_set_surface(window);
        if (window) ANativeWindow_release(window);
    } else {
        program_clear_surface();
    }
}
extern "C" JNIEXPORT void JNICALL
Java_com_algosculptor_emulator_gpulab_NativePrograms_stop(JNIEnv*,jobject) {
    program_clear_surface();
    (void)emulator_program_close_v1();
    draw_device_close();
}

extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_NativeScenes_start(JNIEnv* env,jobject,jobject surface,jint variant) {
    auto* window=ANativeWindow_fromSurface(env,surface);
    if(!window)return demo_bytes(env,"{\"running\":false,\"error\":\"Android surface unavailable\"}");
    const auto result=start_texture_scene(window,static_cast<unsigned>(variant));ANativeWindow_release(window);return demo_bytes(env,result);
}
extern "C" JNIEXPORT jbyteArray JNICALL
Java_com_algosculptor_emulator_gpulab_NativeScenes_stop(JNIEnv* env,jobject) { return demo_bytes(env,stop_texture_scene()); }
