// What this phone allows for running guest code directly: executable memory,
// free address space and the handling of faults. It changes nothing that stays.
#include "host_probe.h"
#include <cerrno>
#include <cinttypes>
#include <csetjmp>
#include <csignal>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <mutex>
#include <sys/auxv.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

namespace {
#if defined(__aarch64__)
constexpr uint32_t kCode[]{0x52800540, 0xd65f03c0};  // mov w0, #42; ret
#elif defined(__x86_64__)
constexpr uint32_t kCode[]{0x00002ab8, 0xc300};  // mov eax, 42; ret
#else
#error "No probe for this processor"
#endif
bool runs(void* code) {
    auto* bytes = static_cast<char*>(code);
    __builtin___clear_cache(bytes, bytes + sizeof(kCode));
    int (*call)();
    std::memcpy(&call, &code, sizeof(call));
    return call() == 42;
}
std::string failure() { return "errno-" + std::to_string(errno); }

// Writable first, executable afterwards.
std::string switched(size_t page) {
    void* p = mmap(nullptr, page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) return failure();
    std::memcpy(p, kCode, sizeof(kCode));
    std::string result = mprotect(p, page, PROT_READ | PROT_EXEC) != 0 ? failure() : runs(p) ? "yes" : "wrong";
    munmap(p, page);
    return result;
}
// One memory seen twice: writable here, executable there.
std::string twice(size_t page) {
    const int fd = int(syscall(SYS_memfd_create, "probe", 1u));
    if (fd < 0) return failure();
    std::string result;
    if (ftruncate(fd, off_t(page)) != 0) {
        result = failure();
    } else {
        void* w = mmap(nullptr, page, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        void* x = mmap(nullptr, page, PROT_READ | PROT_EXEC, MAP_SHARED, fd, 0);
        if (w == MAP_FAILED || x == MAP_FAILED) {
            result = failure();
        } else {
            std::memcpy(w, kCode, sizeof(kCode));
            result = runs(x) ? "yes" : "wrong";
        }
        if (w != MAP_FAILED) munmap(w, page);
        if (x != MAP_FAILED) munmap(x, page);
    }
    close(fd);
    return result;
}

volatile sig_atomic_t caught;
uintptr_t probed;
sigjmp_buf back;
struct sigaction earlier;
void on_fault(int signal, siginfo_t* info, void* context) {
    if (reinterpret_cast<uintptr_t>(info->si_addr) != probed) {
        // A fault of another thread belongs to whoever handled it before.
        if (earlier.sa_flags & SA_SIGINFO) earlier.sa_sigaction(signal, info, context);
        else sigaction(signal, &earlier, nullptr);
        return;
    }
    caught = 1;
    siglongjmp(back, 1);
}
std::string faults(size_t page) {
    void* p = mmap(nullptr, page, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) return failure();
    probed = reinterpret_cast<uintptr_t>(p);
    caught = 0;
    struct sigaction action{};
    action.sa_sigaction = on_fault;
    action.sa_flags = SA_SIGINFO | SA_ONSTACK;
    sigemptyset(&action.sa_mask);
    std::string result;
    if (sigaction(SIGSEGV, &action, &earlier) != 0) {
        result = failure();
    } else {
        if (sigsetjmp(back, 1) == 0) (void)*static_cast<volatile char*>(p);
        sigaction(SIGSEGV, &earlier, nullptr);
        result = caught ? "yes" : "no";
    }
    probed = 0;
    munmap(p, page);
    return result;
}

struct Space { uint64_t top = 0, gap = 0, at = 0, low = 0; };
Space space() {
    Space s;
    std::FILE* f = std::fopen("/proc/self/maps", "r");
    if (!f) return s;
    uint64_t end = 0;
    char line[1024];
    bool starts = true;
    while (std::fgets(line, sizeof(line), f)) {
        uint64_t from, to;
        if (starts && std::sscanf(line, "%" SCNx64 "-%" SCNx64, &from, &to) == 2 && from < uint64_t(1) << 56) {
            if (end == 0) s.low = from;
            if (from - end > s.gap) { s.gap = from - end; s.at = end; }
            end = to;
        }
        starts = std::strchr(line, '\n') != nullptr;
    }
    std::fclose(f);
    s.top = end;
    return s;
}
// Guest programs of a 39-bit address space start here.
std::string place(uint64_t at, uint64_t size) {
#ifndef MAP_FIXED_NOREPLACE
#define MAP_FIXED_NOREPLACE 0x100000
#endif
    void* want = reinterpret_cast<void*>(uintptr_t(at));
    void* p = mmap(want, size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE | MAP_FIXED_NOREPLACE, -1, 0);
    if (p == MAP_FAILED) return failure();
    munmap(p, size);
    return p == want ? "yes" : "moved";
}
}  // namespace

std::string probe_host() {
    static std::mutex once;
    const std::lock_guard<std::mutex> lock(once);
    const size_t page = size_t(sysconf(_SC_PAGESIZE));
    const Space s = space();
    char text[640];
    std::snprintf(text, sizeof(text),
        "page=%zu hwcap=%lx hwcap2=%lx exec-switched=%s exec-twice=%s fault=%s "
        "low-mib=%" PRIu64 " top-gib=%" PRIu64 " gap-gib=%" PRIu64 " gap-at-mib=%" PRIu64
        " at-128m-3g=%s at-4g-60g=%s at-64g-64g=%s",
        page, getauxval(AT_HWCAP), getauxval(AT_HWCAP2), switched(page).c_str(), twice(page).c_str(),
        faults(page).c_str(), s.low >> 20, s.top >> 30, s.gap >> 30, s.at >> 20,
        place(uint64_t(128) << 20, uint64_t(3) << 30).c_str(),
        place(uint64_t(4) << 30, uint64_t(60) << 30).c_str(),
        place(uint64_t(64) << 30, uint64_t(64) << 30).c_str());
    return text;
}
