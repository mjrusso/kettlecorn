#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <unistd.h>
#include <wasi/api.h>

#include "kettlecorn.h"
#include "kettlecorn_platform.h"
#include "snapshot.h"

extern void *__kettlecorn_thread_stack(void);
extern unsigned int __kettlecorn_worker_count(void);
extern void __kettlecorn_rebind_thread(void);
extern void __kettlecorn_exit_thread(void);
extern bool __kettlecorn_stdio_can_snapshot(void);
extern bool __kettlecorn_pipes_can_snapshot(void);
extern bool __kettlecorn_reset_stdio(void);
extern void __kettlecorn_reset_pipe_streams(void);
extern void __kettlecorn_reset_preopens(void);
extern void __wasm_set_tls_base(void *);
extern void kettlecorn_reentry(void *);
extern bool kettlecorn_snapshot_reset_beam_ids(uint64_t start);
extern bool kettlecorn_snapshot_clock_ready(void);
extern bool kettlecorn_snapshot_rebase_wall_clock(void);

uint64_t kettlecorn_snapshot_counter_limit;

_Noreturn void kettlecorn_snapshot_counter_exhausted(void) {
    kettlecorn_fatal("kettlecorn: restore generation's reference and unique-integer range exhausted");
}

struct evp_rand_ctx_st;
struct ossl_lib_ctx_st;
extern struct evp_rand_ctx_st *RAND_get0_primary(struct ossl_lib_ctx_st *);
extern int EVP_RAND_reseed(struct evp_rand_ctx_st *, int,
                           const unsigned char *, size_t,
                           const unsigned char *, size_t);

/* MAX_SNAPSHOT_PAGES is 128 MiB of linear memory and must equal
 * MAX_IMAGE_BYTES in rust/src/engine/snapshot.rs. */
enum { SLOT_LIMIT = 64, WASM_PAGE_BYTES = 65536, MAX_SNAPSHOT_PAGES = 2048 };

struct parked_thread {
    void *stack;
    void *tls;
    kettlecorn_resume_entry entry;
    void *resume_arg;
    uintptr_t resume_value;
    enum kettlecorn_park_role role;
    void (*wake)(void *);
    void *arg;
    bool parked;
    uint32_t thread_id;
};

_Static_assert(offsetof(struct parked_thread, stack) == 0, "reentry.s stack offset");
_Static_assert(offsetof(struct parked_thread, tls) == 4, "reentry.s TLS offset");

enum park_state {
    UNCONFIGURED, DISABLED, BOOTING, PARKING, CAPTURED, REFUSED,
    RESTORED, RESTORED_CHECKPOINTABLE, RELEASED, UNAVAILABLE
};

static struct {
    enum park_state state;
    struct parked_thread threads[SLOT_LIMIT];
    unsigned int count;
    unsigned int parked;
    uint32_t checkpoint_attempt;
    int seed_epoch;
    const volatile int *halt_code;
    void *command_tls;
} park;

static _Thread_local struct parked_thread *slot;

static void unpark_workers(enum park_state next);

int kettlecorn_park_enabled(void) {
    if (park.state == UNCONFIGURED) park.state = snapshot_snapshot_enabled() ? BOOTING : DISABLED;
    return park.state != DISABLED;
}

void kettlecorn_park_register(enum kettlecorn_park_role role, void (*wake)(void *), void *arg) {
    if (slot) abort();
    if (!kettlecorn_park_enabled() || park.state == UNAVAILABLE) return;
    if (park.count == SLOT_LIMIT) {
        unpark_workers(UNAVAILABLE);
        return;
    }
    slot = &park.threads[park.count++];
    *slot = (struct parked_thread) {
        .stack = __kettlecorn_thread_stack(),
        .tls = __builtin_wasm_tls_base(),
        .role = role,
        .wake = wake,
        .arg = arg,
        .thread_id = wasip3_thread_index(),
    };
}

int kettlecorn_park_request(uint32_t attempt) {
    if (!attempt || !kettlecorn_park_enabled() || park.parked ||
        (park.state != BOOTING && park.state != REFUSED && park.state != RELEASED &&
         park.state != RESTORED_CHECKPOINTABLE))
        return 0;
    park.checkpoint_attempt = attempt;
    park.state = PARKING;
    return 1;
}

int kettlecorn_park_requested(void) {
    return park.state == PARKING;
}

const char *kettlecorn_park_status(void) {
    switch (park.state) {
    case PARKING:
    case CAPTURED: return "pending";
    case BOOTING: return "available";
    case REFUSED: return "refused";
    case RELEASED: return "released";
    case RESTORED: return "restored";
    case RESTORED_CHECKPOINTABLE: return "restored_checkpointable";
    default: return "unavailable";
    }
}

int kettlecorn_snapshot_seed_epoch(void) {
    if (!kettlecorn_park_enabled()) return -1;
    return park.seed_epoch;
}

void kettlecorn_park_at(kettlecorn_resume_entry entry, void *arg, uintptr_t value) {
    if (park.state != PARKING) return;
    if (!slot || slot->parked) abort();
    slot->entry = entry;
    slot->resume_arg = arg;
    slot->resume_value = value;
    slot->parked = true;
    ++park.parked;
    while (park.state == PARKING || park.state == CAPTURED) wasip3_thread_suspend();
    slot->parked = false;
    --park.parked;
}

static void unpark_workers(enum park_state next) {
    park.state = next;
    for (unsigned int i = 0; i < park.count; ++i) {
        if (park.threads[i].parked) wasip3_thread_resume_later(park.threads[i].thread_id);
    }
}

void kettlecorn_park_coordinate(const volatile int *exit_code) {
    unsigned int roles = 0;
    for (unsigned int i = 0; i < park.count; ++i) roles |= 1u << park.threads[i].role;
    if (roles != (1u << KC_ROLES) - 1 ||
        !kettlecorn_snapshot_clock_ready()) {
        unpark_workers(REFUSED);
        return;
    }

    /* Wake workers every 2 ms for at most 500 attempts (about 1 s). The comment
     * on PREFLIGHT_TIMEOUT in rust/src/engine/snapshot/gate.rs assumes this bound. */
    for (unsigned int attempt = 0;
         park.state == PARKING && park.parked != park.count && attempt < 500;
         ++attempt) {
        for (unsigned int i = 0; i < park.count; ++i) {
            if (!park.threads[i].parked && park.threads[i].wake)
                park.threads[i].wake(park.threads[i].arg);
        }
        usleep(2000);
    }
    if (park.state != PARKING) return;

    uint64_t handled, emitted;
    size_t pages = __builtin_wasm_memory_size(0);
    if (park.parked != park.count || park.count != __kettlecorn_worker_count() ||
        pages == 0 || pages > MAX_SNAPSHOT_PAGES ||
        !kettlecorn_frame_positions(&handled, &emitted) ||
        !__kettlecorn_stdio_can_snapshot() || !__kettlecorn_pipes_can_snapshot() ||
        !snapshot_snapshot_live_preflight(handled, emitted, park.checkpoint_attempt)) {
        unpark_workers(REFUSED);
        return;
    }

    park.halt_code = exit_code;
    park.command_tls = __builtin_wasm_tls_base();
    if (!__kettlecorn_reset_stdio()) {
        unpark_workers(REFUSED);
        return;
    }
    __kettlecorn_reset_pipe_streams();
    __kettlecorn_reset_preopens();
    park.state = CAPTURED;
    snapshot_list_u8_t image = { .ptr = NULL, .len = pages * WASM_PAGE_BYTES };
    bool released = snapshot_snapshot_point(&image, handled, emitted);
    unpark_workers(released ? RELEASED : REFUSED);
}

void kettlecorn_reenter_worker(void *arg) {
    struct parked_thread *worker = arg;
    if (slot != worker) abort();
    __kettlecorn_rebind_thread();
    worker->thread_id = wasip3_thread_index();
    worker->entry(worker->resume_arg, worker->resume_value);
    __kettlecorn_exit_thread();
}

static void reseed_crypto(void) {
    struct evp_rand_ctx_st *primary = RAND_get0_primary(NULL);
    if (!primary || EVP_RAND_reseed(primary, 1, NULL, 0, NULL, 0) != 1) abort();
}

void exports_snapshot_resume(uint32_t generation, bool checkpointable) {
    __wasm_set_tls_base(park.command_tls);
    if (park.state != CAPTURED || !park.halt_code || park.count == 0 ||
        park.count > SLOT_LIMIT || park.parked != park.count)
        abort();
    if (generation >= KETTLECORN_RESTORE_GENERATIONS) abort();
    uint64_t start = KETTLECORN_RESTORED_ID_BASE + generation * KETTLECORN_RESTORED_ID_RANGE;
    if (!kettlecorn_snapshot_reset_beam_ids(start)) abort();
    park.seed_epoch = generation + 1;
    kettlecorn_snapshot_counter_limit = start + KETTLECORN_RESTORED_ID_RANGE;
    reseed_crypto();
    if (!kettlecorn_snapshot_rebase_wall_clock()) abort();
    kettlecorn_frame_positions_reset();
    park.state = checkpointable ? RESTORED_CHECKPOINTABLE : RESTORED;
    park.parked = 0;
    for (unsigned int i = 0; i < park.count; ++i) {
        struct parked_thread *worker = &park.threads[i];
        if (!worker->entry || !worker->stack || !worker->tls || !worker->parked) abort();
        worker->parked = false;
        uint32_t thread = wasip3_thread_new_indirect(kettlecorn_reentry, worker);
        if (thread == UINT32_MAX) abort();
        wasip3_thread_resume_later(thread);
    }
    kettlecorn_wait_for_halt(park.halt_code);
}
