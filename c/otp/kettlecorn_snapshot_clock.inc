/* Included in erl_time_sup.c to read and update its private time_sup state. */
static void snapshot_init_clock(void) {
#ifdef ERTS_HAVE_OS_MONOTONIC_TIME_SUPPORT
    if (time_sup.r.o.warp_mode == ERTS_MULTI_TIME_WARP_MODE && kettlecorn_park_enabled())
        time_sup.r.o.os_corrected_monotonic_time = 1;
#endif
}

bool kettlecorn_snapshot_clock_ready(void) {
#ifdef ERTS_HAVE_OS_MONOTONIC_TIME_SUPPORT
    return time_sup.r.o.get_time == get_os_corrected_time;
#else
    return false;
#endif
}

bool kettlecorn_snapshot_rebase_wall_clock(void) {
#ifdef ERTS_HAVE_OS_MONOTONIC_TIME_SUPPORT
    ErtsMonotonicTime os_monotonic, monotonic, offset;
    ErtsSystemTime wall;
    if (!kettlecorn_snapshot_clock_ready())
        return false;

    os_times(&os_monotonic, &wall);
    if (__builtin_add_overflow(os_monotonic, time_sup.r.o.moffset, &monotonic) ||
        __builtin_sub_overflow(wall, monotonic, &offset))
        return false;

    if (offset != get_time_offset()) {
        set_time_offset(offset);
        if (no_time_offset_monitors)
            schedule_send_time_offset_changed_notifications(offset);
    }
    return true;
#else
    return false;
#endif
}
