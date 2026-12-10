pub(super) fn purge_import_buffers() {
    // On musl, mimalloc can keep the freed import buffer while the blocking worker
    // idles. Force a collection so the launcher returns that memory.
    #[cfg(all(target_os = "linux", target_env = "musl"))]
    {
        use mimalloc as _;

        unsafe extern "C" {
            safe fn mi_collect(force: bool);
        }
        mi_collect(true);
    }
}
