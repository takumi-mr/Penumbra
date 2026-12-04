//! The layout of the generated initramfs (ADR-0098).

use penumbra_microvm::initramfs::initramfs;

/// Reads a `newc` archive back as `(name, mode, data)`.
fn entries(mut rest: &[u8]) -> Vec<(String, u32, Vec<u8>)> {
    let mut found = Vec::new();
    let mut offset = 0_usize;
    loop {
        assert_eq!(&rest[..6], b"070701");
        let field = |i: usize| {
            let hex = std::str::from_utf8(&rest[6 + i * 8..14 + i * 8]).expect("ascii");
            u32::from_str_radix(hex, 16).expect("hex") as usize
        };
        let (mode, size, namesize) = (field(1), field(6), field(11));
        let name = String::from_utf8(rest[110..110 + namesize - 1].to_vec()).expect("name");
        assert_eq!(rest[110 + namesize - 1], 0);
        let data_at = (offset + 110 + namesize).next_multiple_of(4) - offset;
        let data = rest[data_at..data_at + size].to_vec();
        let next = (offset + data_at + size).next_multiple_of(4) - offset;
        found.push((name.clone(), u32::try_from(mode).expect("mode"), data));
        offset += next;
        rest = &rest[next..];
        if name == "TRAILER!!!" {
            assert_eq!(rest.len(), 0);
            return found;
        }
    }
}

#[test]
fn it_holds_the_console_and_the_program_as_init() {
    // Lengths that need padding and ones that do not.
    for len in [0_usize, 1, 3, 4, 5] {
        let program = vec![7_u8; len];
        let found = entries(&initramfs(&program).expect("small"));
        let names: Vec<&str> = found.iter().map(|e| e.0.as_str()).collect();
        assert_eq!(names, ["dev", "dev/console", "init", "TRAILER!!!"]);
        assert_eq!(found[1].1, 0o020_600, "a character device");
        assert_eq!(found[2].1, 0o100_755, "an executable file");
        assert_eq!(found[2].2, program);
    }
}
