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
    // The last 12 words in the pushbuffer draw the lower gate and ship.
    // Scissors on fullscreen triangles define all sprites.
    adr x10, more_draws
    add x11, x27, #0x1d8
    mov w12, #6
copy_draw:
    ldr x9,[x10],#8
    str x9,[x11],#8
    subs w12,w12,#1
    b.ne copy_draw
    // Midnight clear, teal gates, amber ship. Edit guest MOV32I immediates.
    mov w9,#0x3d80
    lsl w9,w9,#16
    str w9,[x27,#0x6c]
    mov w9,#0x3e40
    lsl w9,w9,#16
    str w9,[x27,#0x7c]
    adr x10, colors
    ldr x9,[x10]
    str x9,[x27,#0xb78]
    ldr x9,[x10,#8]
    str x9,[x27,#0xc78]
    adr x28,controls
    mov w13,#3
    mov w14,#15
    mov w15,#1
    mov w16,#0
    mov w17,#0
next_tick:
    ldr w9,[x28]
    cbnz w9,next_tick
    ldr w9,[x28,#4]
    tbz w9,#0,no_up
    cbz w13,no_up
    sub w13,w13,#1
no_up:
    tbz w9,#1,no_down
    cmp w13,#7
    b.hs no_down
    add w13,w13,#1
no_down:
    add w16,w16,#1
    cmp w16,#3
    b.lo draw_frame
    mov w16,#0
    cbz w14,new_gate
    sub w14,w14,#1
    b draw_frame
new_gate:
    mov w14,#15
    mov w9,#5
    sub w15,w9,w15
    add w17,w17,#1
    str w17,[x28,#8]
draw_frame:
    transact 3, dequeue
    ldr w9,[x25,#16]
    cbnz w9,failed
    add w9,w14,#1
    orr w9,w14,w9,lsl #16
    str w9,[x27,#0xec]
    lsl w9,w15,#16
    str w9,[x27,#0xf4]
    add w9,w15,#3
    movk w9,#8,lsl #16
    str w9,[x27,#0x1dc]
    add w9,w13,#1
    orr w9,w13,w9,lsl #16
    str w9,[x27,#0x1fc]
    submit_arguments 2, 130, 0, 0
    ioctl_request submit_request, w21
    transact 7, queue
    mov w9,#1
    str w9,[x28]
    cmp w14,#2
    b.ne next_tick
    sub w9,w13,w15
    cmp w9,#3
    b.lo next_tick
    svc #0x07
    .balign 8
more_draws:
    .word 0x20010382,0,0x20010485,0x40060000
    .word 0x20010851,0xc00,0x20010381,0x30002
    .word 0x20010382,0,0x20010485,0x40060000
colors:
    .quad 0x0103f4000007f002,0x0103f0000007f001
