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
