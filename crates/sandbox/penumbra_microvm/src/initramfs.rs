//! An initramfs that holds one program as the guest's init (ADR-0098).
//!
//! The kernel unpacks a `newc` cpio archive. This one holds `/init` and `/dev/console`, so that
//! the program's output reaches the serial console. It is enough for a statically linked guest
//! agent with no root disk.

/// Writes one entry of a `newc` cpio archive.
fn entry(
    out: &mut Vec<u8>,
    ino: u32,
    name: &str,
    mode: u32,
    rdev: (u32, u32),
    data: &[u8],
) -> Option<()> {
    let namesize = u32::try_from(name.len() + 1).ok()?;
    let size = u32::try_from(data.len()).ok()?;
    let fields = [
        ino, mode, 0, 0, 1, 0, size, 0, 0, rdev.0, rdev.1, namesize, 0,
    ];
    out.extend_from_slice(b"070701");
    for field in fields {
        out.extend_from_slice(format!("{field:08X}").as_bytes());
    }
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    out.resize(out.len().next_multiple_of(4), 0);
    out.extend_from_slice(data);
    out.resize(out.len().next_multiple_of(4), 0);
    Some(())
}

/// Builds the archive with `init` as `/init`. `None` if `init` is too large for the format
/// (4 GiB or more).
#[must_use]
pub fn initramfs(init: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    entry(&mut out, 1, "dev", 0o040_755, (0, 0), &[])?;
    // A character device 5:1, the console.
    entry(&mut out, 2, "dev/console", 0o020_600, (5, 1), &[])?;
    entry(&mut out, 3, "init", 0o100_755, (0, 0), init)?;
    entry(&mut out, 4, "TRAILER!!!", 0, (0, 0), &[])?;
    Some(out)
}
