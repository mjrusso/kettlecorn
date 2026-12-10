    .text
    .functype __wasm_set_stack_pointer (i32) -> ()
    .functype __wasm_set_tls_base (i32) -> ()
    .functype kettlecorn_reenter_worker (i32) -> ()
    .globl kettlecorn_reentry
    .type kettlecorn_reentry,@function

kettlecorn_reentry:
    .functype kettlecorn_reentry (i32) -> ()
    local.get 0
    i32.load 0
    call __wasm_set_stack_pointer
    local.get 0
    i32.load 4
    call __wasm_set_tls_base
    local.get 0
    call kettlecorn_reenter_worker
    end_function
