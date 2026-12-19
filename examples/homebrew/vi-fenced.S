// Original producer test. Queue before writing, then signal via committed IPC.
.set FENCED_SCANOUT, 1
.include "examples/homebrew/vi-scanout.S"
