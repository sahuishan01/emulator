// Original static NRO0 fixture. All labels are resolved by LLVM, not our decoder.
.text

.global _start
_start:
    b entry
    .word 0
    .quad 0
    .ascii "NRO0"
    .word 0
    .word image_end - _start
    .word 0
    .word 0
    .word rodata - _start
    .word rodata - _start
    .word data - rodata
    .word data - _start
    .word image_end - data
    .word 0x1000
    .word 0
    .zero 32
    .zero 32
entry:
    mrs x19, tpidrro_el0
    adr x1, data
    movz x2, #4096
    movz w3, #0
    svc #0x15
    cbnz w0, failed
    add x21, x1, #0
    adr x1, sm_port
    svc #0x1f
    cbnz w0, failed
    add x20, x1, #0
.macro install_request source
    adr x10, \source
    .set copy_offset, 0
    .rept 12
    ldr x9, [x10, #copy_offset]
    str x9, [x19, #copy_offset]
    .set copy_offset, copy_offset + 8
    .endr
.endm
.macro send_request handle
    add x0, \handle, #0
    svc #0x21
    cbnz w0, failed
    ldr w9, [x19, #24]
    cbnz w9, failed
.endm

.macro send_nv
    send_request x22
    ldr w9, [x19, #32]
    cbnz w9, failed
.endm
.macro ioctl_request source
    install_request \source
    str w25, [x19, #12]
    str w25, [x19, #24]
    str w23, [x19, #48]
    send_nv
.endm
    install_request initialize_request
    send_request x20
    install_request service_request
    send_request x20
    ldr w22, [x19, #12]
    cbz w22, failed
    install_request nv_request
    str w21, [x19, #16]
    send_request x22
    add x0, x21, #0
    svc #0x16
    cbnz w0, failed
    install_request open_request
    adr x9, device_path
    str w9, [x19, #12]
    send_request x22
    ldr w9, [x19, #36]
    cbnz w9, failed
    ldr w23, [x19, #32]
    cbz w23, failed
    // File descriptors and memory ownership survive closing the original session.
    install_request clone_request
    send_request x22
    ldr w26, [x19, #12]
    cbz w26, failed
    add x0, x22, #0
    svc #0x16
    cbnz w0, failed
    add x22, x26, #0
    adr x25, arguments
    movz w9, #4096
    str w9, [x25]
    movz w9, #0
    str w9, [x25, #4]
    ioctl_request create_request
    ldr w24, [x25, #4]
    cbz w24, failed
    str w24, [x25]
    movz w9, #0
    str w9, [x25, #4]
    movz w9, #1
    str w9, [x25, #8]
    movz w9, #0
    str w9, [x25, #12]
    str x9, [x25, #16]
    adr x27, imported_source
    str x27, [x25, #24]
    ioctl_request alloc_request
    ldr w9, [x25, #12]
    subs wzr, w9, #1, lsl #12
    b.ne failed

    .ifdef FENCED_SCANOUT
    .macro open_fence_device path, size
    install_request open_request
    movz w9, #\size
    str w9, [x19, #8]
    adr x9, \path
    str w9, [x19, #12]
    send_request x22
    ldr w9, [x19, #36]
    cbnz w9, failed
    .endm
    open_fence_device gpu_path, 15
    open_fence_device ctrl_path, 16
    ldr w23, [x19, #32]
    .endif
    install_request vi_request
    send_request x20
    ldr w26, [x19, #12]
    install_request display_request
    send_request x26
    ldr w26, [x19, #12]
    install_request relay_request
    send_request x26
    ldr w26, [x19, #12]

.macro transact code, parcel
    install_request binder_request
    adr x9, \parcel
    str w9, [x19, #12]
    adr x9, arguments
    str w9, [x19, #24]
    movz w9, #\code
    str w9, [x19, #52]
    send_request x26
.endm
    adr x9, buffer_id
    str w24, [x9]
    transact 10, connect
    transact 14, allocate
    transact 3, dequeue
    .ifdef FENCED_SCANOUT
    transact 7, queue
    .endif
    // Two rows of two RGBA pixels with eight padding bytes per row.
    adr x10, palette
    ldr x9, [x10]
    str x9, [x27, #64]
    ldr x9, [x10, #8]
    str x9, [x27, #80]
    .ifdef FENCED_SCANOUT
    movz w9, #1
    str w9, [x25]
    ioctl_request increment_request
    adr x9, queue_fences
    str wzr, [x9]
    .else
    transact 7, queue
    .endif
    adr x9, buffer_offset
    movz w10, #96
    str w10, [x9]
    adr x9, buffer_slot
    movz w10, #1
    str w10, [x9]
    adr x9, queued_slot
    str w10, [x9]
    // Remove the first slot, so dequeue selects the second.
    transact 14, remove_first
    transact 14, allocate
    transact 3, dequeue
    adr x10, palette
    ldr x9, [x10, #8]
    str x9, [x27, #96]
    ldr x9, [x10]
    str x9, [x27, #112]
    transact 7, queue
    svc #0x07
failed:
    .word 0
    .balign 4096
rodata:
sm_port:
    .asciz "sm:"
device_path:
    .ascii "/dev/nvmap"
    .balign 16
initialize_request:
    .word 4, 0x8000000a, 1
    .quad 0
    .zero 12
    .ascii "SFCI"
    .word 0, 0, 0
    .quad 0
    .zero 256 - (. - initialize_request)
service_request:
    .word 4, 10
    .zero 8
    .ascii "SFCI"
    .word 0, 1, 0
    .ascii "nvdrv\0\0\0"
    .zero 256 - (. - service_request)
nv_request:
    .word 4, 0x80000009
    .word 4
    .word 0xffff8001, 0
    .zero 12
    .ascii "SFCI"
    .word 0, 3, 0
    .word 4096
    .zero 256 - (. - nv_request)
clone_request:
    .word 5, 8
    .zero 8
    .ascii "SFCI"
    .word 0, 2, 0
    .zero 256 - (. - clone_request)
open_request:
    .word 0x00100004, 8
    .word 10, 0, 0
    .zero 12
    .ascii "SFCI"
    .word 0, 0, 0
    .zero 256 - (. - open_request)
.macro ioctl_template name, size, code
\name:
    .word 0x01100004, 10
    .word \size, 0, 0
    .word \size, 0, 0
    .ascii "SFCI"
    .word 0, 1, 0
    .word 0, \code
    .zero 256 - (. - \name)
.endm
    .ifdef FENCED_SCANOUT
    ioctl_template increment_request, 4, 0xc0040015
gpu_path:
    .ascii "/dev/nvhost-gpu"
ctrl_path:
    .ascii "/dev/nvhost-ctrl"
    .balign 16
    .endif
    ioctl_template create_request, 8, 0xc0080101
    ioctl_template alloc_request, 32, 0xc0200104

vi_request:
    .word 4,10,0,0
    .ascii "SFCI"
    .word 0,1,0
    .ascii "vi:u\0\0\0\0"
    .zero 96 - (. - vi_request)
display_request:
    .word 4,8,0,0
    .ascii "SFCI"
    .word 0,0,0
    .zero 96 - (. - display_request)
relay_request:
    .word 4,8,0,0
    .ascii "SFCI"
    .word 0,100,0
    .zero 96 - (. - relay_request)
binder_request:
    .word 0x01100004,11
    .word 512,0,0,256,0,0
    .ascii "SFCI"
    .word 0,0,0,1,0,0
    .zero 96 - (. - binder_request)
palette:
    .word 0xff0000ff,0xff00ff00,0xffff0000,0xffffffff
    .balign 4096
data:
    .zero 4096
arguments:
    .zero 256
.macro parcel name
\name:
    .word \name\()_end - \name - 16,16,0,\name\()_end - \name
    .word 0x100,34
    // UTF-16 android.gui.IGraphicBufferProducer
    .short 97,110,100,114,111,105,100,46,103,117,105,46,73,71,114,97,112,104,105,99,66,117,102,102,101,114,80,114,111,100,117,99,101,114,0
    .balign 4
.endm
    parcel connect
    .word 0,2,0
connect_end:
    parcel remove_first
    .word 0,0
remove_first_end:
    parcel dequeue
    .word 0,2,2,1,0
dequeue_end:
    parcel queue
queued_slot:
    .word 0,84,0
    .ifdef FENCED_SCANOUT
    .zero 48
queue_fences:
    .word 1,1,1
    .zero 24
    .else
    .zero 84
    .endif
queue_end:
    parcel allocate
buffer_slot:
    .word 0,1,364,0
    .word 0x47424652,2,2,4,1,0,42,0,0,81,-1
buffer_id:
    .word 0,0,0xdaffcaff,42,0,0,1,1,4,32,1,0
    .word 2,2,0x00532120,1,1,16,0
buffer_offset:
    .word 64,0,0,0,0,0,0,32
    .zero 53*4
allocate_end:
    .balign 4096
imported_source:
    .zero 4096
image_end:
