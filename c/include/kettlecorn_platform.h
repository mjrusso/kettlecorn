#ifndef KETTLECORN_PLATFORM_H
#define KETTLECORN_PLATFORM_H

#if defined(__EMSCRIPTEN__) || defined(ERTS_EMSCRIPTEN) || defined(__wasi__)
#define KETTLECORN_WASM 1
#endif

#ifndef __ASSEMBLER__
#include <stdint.h>

enum kettlecorn_park_role {
    KC_SCHEDULER, KC_DIRTY_CPU, KC_DIRTY_IO, KC_AUX,
    KC_POLL, KC_TRACE, KC_ASYNC, KC_BRIDGE, KC_ROLES
};
/* A restored worker starts in `entry` with the saved arguments. */
typedef void (*kettlecorn_resume_entry)(void *arg, uintptr_t value);

#ifdef __wasi__
#include <stdbool.h>
#include <stddef.h>
void kettlecorn_scheduler_yield(void);
void kettlecorn_scheduler_wait(void);
_Noreturn void kettlecorn_wait_for_halt(const volatile int *exit_code);

void kettlecorn_park_register(enum kettlecorn_park_role role, void (*wake)(void *), void *arg);
int kettlecorn_park_enabled(void);
int kettlecorn_park_request(uint32_t attempt);
int kettlecorn_park_requested(void);
const char *kettlecorn_park_status(void);
int kettlecorn_snapshot_seed_epoch(void);
void kettlecorn_park_at(kettlecorn_resume_entry entry, void *arg, uintptr_t value);
void kettlecorn_park_coordinate(const volatile int *exit_code);

/* A booted checkpointable VM seeds its reference counters below 2^62.
 * Restoring with generation g restarts the reference and unique-integer
 * counters at 2^62 + g * 2^40 and aborts if one reaches the next generation's
 * start, so copies restored with distinct generations never share IDs. The
 * generation count, 2^22, must equal GENERATIONS in rust/src/engine/snapshot.rs. */
#define KETTLECORN_RESTORED_ID_BASE (UINT64_C(1) << 62)
#define KETTLECORN_RESTORED_ID_RANGE (UINT64_C(1) << 40)
#define KETTLECORN_RESTORE_GENERATIONS (KETTLECORN_RESTORED_ID_BASE / KETTLECORN_RESTORED_ID_RANGE)
extern uint64_t kettlecorn_snapshot_counter_limit;
_Noreturn void kettlecorn_snapshot_counter_exhausted(void);

static inline void kettlecorn_snapshot_check_counter(uint64_t value) {
    if (kettlecorn_snapshot_counter_limit && value >= kettlecorn_snapshot_counter_limit)
        kettlecorn_snapshot_counter_exhausted();
}

static inline uint64_t kettlecorn_snapshot_boot_ref_seed(uint64_t value) {
    return kettlecorn_park_enabled() ? value & (KETTLECORN_RESTORED_ID_BASE - 1) : value;
}

/* Reduction budgets (c/nif/kettlecorn_budget.c), called from erl_process.c. */
struct process;
void *kettlecorn_budget_inherit(struct process *parent);
void kettlecorn_budget_charge(struct process *p, long reds);
void kettlecorn_budget_release(void *budget);
#else
static inline void kettlecorn_park_register(enum kettlecorn_park_role role,
                                           void (*wake)(void *), void *arg) {
    (void)role;
    (void)wake;
    (void)arg;
}

static inline int kettlecorn_park_enabled(void) { return 0; }
static inline int kettlecorn_park_requested(void) { return 0; }

static inline void kettlecorn_park_at(kettlecorn_resume_entry entry, void *arg, uintptr_t value) {
    (void)entry;
    (void)arg;
    (void)value;
}
#endif
#endif

#endif
