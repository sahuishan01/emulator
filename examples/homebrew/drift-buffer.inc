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
    .word 0,16,8,1,0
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
    .word 0x47424652,16,8,16,1,0,42,0,0,81,-1
buffer_id:
    .word 0,0,0xdaffcaff,42,0,0,1,1,16,512,1,0
    .word 16,8,0x00532120,1,1,64,0
buffer_offset:
    .word 2048,0,0,0,0,0,0,512
    .zero 53*4
allocate_end:
    .balign 16
controls:
    .word 0,0,0
