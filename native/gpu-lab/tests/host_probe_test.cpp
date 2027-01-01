#include "host_probe.h"
#include <cstdio>
int main() {
    // Twice, as it must leave nothing behind.
    for (int i = 0; i < 2; ++i) {
        const auto text = probe_host();
        std::puts(text.c_str());
        for (const char* need : {"page=", "exec-switched=yes", "exec-twice=yes", "fault=yes", "gap-gib="})
            if (text.find(need) == std::string::npos) return 1;
    }
}
