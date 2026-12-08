fn main() {
    #[cfg(target_os = "macos")]
    unsafe {
        use std::ffi::CString;
        let dir = std::env::args().nth(1).unwrap_or("/tmp/bdtest".into());
        let c = CString::new(dir.clone()).unwrap();
        for (name, common, dirattr, fileattr) in [
            (
                "A: NAME|OBJTYPE|FLAGS",
                0x80000000u32 | 0x20000000 | 0x1 | 0x8 | 0x40000,
                0u32,
                0u32,
            ),
            (
                "B: NAME|OBJTYPE|DEVID|FLAGS",
                0x80000000u32 | 0x20000000 | 0x1 | 0x8 | 0x2 | 0x40000,
                0,
                0,
            ),
            (
                "C: NAME|OBJTYPE + LINK|ALLOC",
                0x80000000u32 | 0x20000000 | 0x1 | 0x8,
                0,
                0x1 | 0x5,
            ),
            (
                "D: NAME|OBJTYPE|FLAGS + LINK|ALLOC",
                0x80000000u32 | 0x20000000 | 0x1 | 0x8 | 0x40000,
                0,
                0x1 | 0x5,
            ),
            (
                "E: NAME|OBJTYPE|FLAGS + dirMNT + LINK|ALLOC",
                0x80000000u32 | 0x20000000 | 0x1 | 0x8 | 0x40000,
                0x4,
                0x1 | 0x5,
            ),
        ] {
            let fd = libc::open(
                c.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            );
            if fd < 0 {
                println!("open fail");
                continue;
            }
            let mut al: libc::attrlist = std::mem::zeroed();
            al.bitmapcount = 5;
            al.commonattr = common;
            al.dirattr = dirattr;
            al.fileattr = fileattr;
            let mut buf = vec![0u8; 65536];
            let n = libc::getattrlistbulk(
                fd,
                &mut al as *mut _ as *mut _,
                buf.as_mut_ptr() as *mut _,
                buf.len(),
                0,
            );
            println!(
                "=== {name}: n={n} errno={}",
                if n < 0 { *libc::__error() } else { 0 }
            );
            if n > 0 {
                let len = u32::from_ne_bytes(buf[0..4].try_into().unwrap()) as usize;
                println!(
                    "  entry_len={len} rc={:#x} rd={:#x} rf={:#x}",
                    u32::from_ne_bytes(buf[4..8].try_into().unwrap()),
                    u32::from_ne_bytes(buf[12..16].try_into().unwrap()),
                    u32::from_ne_bytes(buf[16..20].try_into().unwrap())
                );
                println!("  full={:02x?}", &buf[..len.min(96)]);
            }
            libc::close(fd);
        }
    }
}
