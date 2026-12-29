//! Telling whether a host and a viewer are looking at the same screen. A viewer
//! that viewed its own would send each key and pointer movement to the host,
//! which would deliver it to the viewer, which would send it again.

/// Names the desktop session this process belongs to: the same for every process
/// in it, containers included, and different for any other. `None` where that
/// cannot be told.
#[cfg(target_os = "linux")]
pub fn session() -> Option<String> {
    use std::os::unix::fs::MetadataExt;

    let boot = std::fs::read("/proc/sys/kernel/random/boot_id").ok()?;
    let runtime = std::fs::metadata(std::env::var_os("XDG_RUNTIME_DIR")?).ok()?;
    let parts = [
        &boot[..],
        &runtime.dev().to_le_bytes(),
        &runtime.ino().to_le_bytes(),
    ];
    // FNV-1a: host and viewer may be different builds, so the hash must be one
    // that stays the same. It only hides the boot id, which needs no more.
    let hash = parts
        .into_iter()
        .flatten()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        });
    Some(format!("{hash:016x}"))
}

#[cfg(not(target_os = "linux"))]
pub fn session() -> Option<String> {
    None
}
