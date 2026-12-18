//! Random bytes from the system, on Linux (`getrandom`) and macOS (`/dev/urandom`).

/// Fill `buf` with random bytes; any failure is an error.
pub fn fill(buf: &mut [u8]) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let n = rustix::rand::getrandom(&mut *buf, rustix::rand::GetRandomFlags::empty())?;
        if n != buf.len() {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, format!("getrandom gave {n} of {} bytes", buf.len())));
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        use std::io::Read;
        std::fs::File::open("/dev/urandom")?.read_exact(buf)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn two_fills_differ_and_fill_everything() {
        let (mut a, mut b) = ([0u8; 32], [0u8; 32]);
        super::fill(&mut a).unwrap();
        super::fill(&mut b).unwrap();
        assert_ne!(a, b);
        assert!(a.iter().any(|x| *x != 0));
    }
}
