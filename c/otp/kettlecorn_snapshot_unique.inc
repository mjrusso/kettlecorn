/* Included in erl_bif_unique.c for its private counter storage. */
#include "kettlecorn_platform.h"

static bool reset_scheduler_ids(ErtsSchedulerData *esdp, uint64_t start,
                                uint64_t first, uint64_t limit) {
    if (esdp->ref < first || esdp->ref >= limit ||
        esdp->unique < first || esdp->unique >= limit)
        return false;

    esdp->ref = start;
    esdp->unique = start;
    return true;
}

bool kettlecorn_snapshot_reset_beam_ids(uint64_t start) {
    uint64_t reference = (uint64_t)erts_atomic64_read_mb(&global_reference.count);
    uint64_t monotonic =
        (uint64_t)erts_atomic64_read_mb(&raw_unique_monotonic_integer.w.value);
    uint64_t unique = (uint64_t)erts_atomic64_read_nob(&unique_data.w.val1);
    uint64_t first = 0;
    uint64_t limit = KETTLECORN_RESTORED_ID_BASE;
    if (kettlecorn_snapshot_counter_limit) {
        limit = kettlecorn_snapshot_counter_limit;
        if (limit <= KETTLECORN_RESTORED_ID_BASE || limit > (UINT64_C(1) << 63) ||
            (limit - KETTLECORN_RESTORED_ID_BASE) % KETTLECORN_RESTORED_ID_RANGE)
            return false;
        first = limit - KETTLECORN_RESTORED_ID_RANGE;
    }
    /* Before its first increment, an atomic allocator is one below its range. */
    uint64_t min = first ? first - 1 : 0;
    if (reference < min || reference >= limit ||
        ((!first && unique == UINT64_MAX) ? false : unique < min || unique >= limit) ||
        ((!first && monotonic == UINT64_MAX) ? false : monotonic < min || monotonic >= limit))
        return false;

    for (Uint i = 0; i < erts_no_schedulers; ++i)
        if (!reset_scheduler_ids(ERTS_SCHEDULER_IX(i), start, first, limit))
            return false;
    for (Uint i = 0; i < erts_no_dirty_cpu_schedulers; ++i)
        if (!reset_scheduler_ids(ERTS_DIRTY_CPU_SCHEDULER_IX(i), start, first, limit))
            return false;
    for (Uint i = 0; i < erts_no_dirty_io_schedulers; ++i)
        if (!reset_scheduler_ids(ERTS_DIRTY_IO_SCHEDULER_IX(i), start, first, limit))
            return false;

    /* The atomic allocators increment before returning the next value. */
    erts_atomic64_set_mb(&global_reference.count, (erts_aint64_t)(start - 1));
    erts_atomic64_set_mb(&raw_unique_monotonic_integer.w.value,
                         (erts_aint64_t)(start - 1));
    erts_atomic64_set_mb(&unique_data.w.val1, (erts_aint64_t)(start - 1));
    return true;
}
