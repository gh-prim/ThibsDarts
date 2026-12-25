//! Capture des caméras USB par V4L2 (Linux) : MJPEG 1280x720 à 30 images/s, comme la version
//! Python. Les images compressées sont rendues telles quelles, sans les décoder.
//!
//! Écrit directement sur l'interface du noyau (ioctl et mémoire partagée), sans bibliothèque.
//! Les structures sont définies partout pour que leur taille soit vérifiée par les tests sur
//! n'importe quelle machine ; la capture elle-même n'existe que sous Linux.

#![allow(dead_code)]

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PixFormat {
    pub width: u32,
    pub height: u32,
    pub pixelformat: u32,
    pub field: u32,
    pub bytesperline: u32,
    pub sizeimage: u32,
    pub colorspace: u32,
    pub private: u32,
    pub flags: u32,
    pub ycbcr_enc: u32,
    pub quantization: u32,
    pub xfer_func: u32,
}

/// `struct v4l2_format` : l'union du noyau fait 200 octets, alignée sur 8.
#[repr(C)]
pub struct Format {
    pub kind: u32,
    pad: u32,
    pub pix: PixFormat,
    rest: [u64; 19],
}

/// `struct v4l2_requestbuffers`.
#[repr(C)]
pub struct RequestBuffers {
    pub count: u32,
    pub kind: u32,
    pub memory: u32,
    pub capabilities: u32,
    pub flags: u8,
    reserved: [u8; 3],
}

/// `struct v4l2_buffer` (noyau 64 bits).
#[repr(C)]
pub struct Buffer {
    pub index: u32,
    pub kind: u32,
    pub bytesused: u32,
    pub flags: u32,
    pub field: u32,
    pub timestamp: [i64; 2],
    pub timecode: [u32; 4],
    pub sequence: u32,
    pub memory: u32,
    /// Union : pour la mémoire partagée, le décalage à donner à mmap.
    pub offset: u64,
    pub length: u32,
    reserved2: u32,
    request_fd: u32,
}

/// `struct v4l2_streamparm` : type puis union de 200 octets, alignée sur 4.
#[repr(C)]
pub struct StreamParm {
    pub kind: u32,
    pub capability: u32,
    pub capturemode: u32,
    pub numerator: u32,
    pub denominator: u32,
    pub extendedmode: u32,
    pub readbuffers: u32,
    rest: [u32; 44],
}

pub const CAPTURE: u32 = 1;
pub const MMAP: u32 = 1;
pub const MJPG: u32 = u32::from_le_bytes(*b"MJPG");

/// Numéro d'un ioctl vidéo : sens (1 écriture, 3 lecture et écriture), taille de la structure, numéro.
pub const fn request(dir: u64, nr: u64, size: usize) -> u64 {
    (dir << 30) | ((size as u64) << 16) | ((b'V' as u64) << 8) | nr
}

pub const S_FMT: u64 = request(3, 5, std::mem::size_of::<Format>());
pub const REQBUFS: u64 = request(3, 8, std::mem::size_of::<RequestBuffers>());
pub const QUERYBUF: u64 = request(3, 9, std::mem::size_of::<Buffer>());
pub const QBUF: u64 = request(3, 15, std::mem::size_of::<Buffer>());
pub const DQBUF: u64 = request(3, 17, std::mem::size_of::<Buffer>());
pub const STREAMON: u64 = request(1, 18, 4);
pub const STREAMOFF: u64 = request(1, 19, 4);
pub const S_PARM: u64 = request(3, 22, std::mem::size_of::<StreamParm>());

#[cfg(target_os = "linux")]
pub use linux::Capture;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::ffi::{c_int, c_ulong, c_void};
    use std::io;
    use std::os::fd::AsRawFd;

    #[repr(C)]
    struct PollFd {
        fd: c_int,
        events: i16,
        revents: i16,
    }

    extern "C" {
        fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
        fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, offset: i64) -> *mut c_void;
        fn munmap(addr: *mut c_void, len: usize) -> c_int;
        fn poll(fds: *mut PollFd, n: c_ulong, timeout_ms: c_int) -> c_int;
    }

    /// Une caméra ouverte, en cours de capture.
    pub struct Capture {
        file: std::fs::File,
        /// Tampons partagés avec le noyau : adresse et taille.
        maps: Vec<(*mut c_void, usize)>,
        pub size: (u32, u32),
    }

    // SAFETY : les tampons ne sont lus que par le fil qui possède la capture.
    unsafe impl Send for Capture {}

    fn call<T>(fd: c_int, req: u64, arg: &mut T) -> io::Result<()> {
        loop {
            // SAFETY : `arg` est une structure de la taille codée dans `req`, vivante pendant l'appel.
            let r = unsafe { ioctl(fd, req as c_ulong, arg as *mut T) };
            if r >= 0 {
                return Ok(());
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    impl Capture {
        pub fn open(path: &str) -> io::Result<Self> {
            let file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
            let fd = file.as_raw_fd();
            // SAFETY : structures du noyau faites d'entiers, valides remplies de zéros.
            let mut fmt: Format = unsafe { std::mem::zeroed() };
            fmt.kind = CAPTURE;
            fmt.pix.width = 1280;
            fmt.pix.height = 720;
            fmt.pix.pixelformat = MJPG;
            call(fd, S_FMT, &mut fmt)?;
            if fmt.pix.pixelformat != MJPG {
                return Err(io::Error::other("la caméra ne donne pas de MJPEG"));
            }
            // SAFETY : idem.
            let mut parm: StreamParm = unsafe { std::mem::zeroed() };
            parm.kind = CAPTURE;
            parm.numerator = 1;
            parm.denominator = 30;
            // Certaines caméras refusent le réglage de cadence : elles gardent la leur.
            let _ = call(fd, S_PARM, &mut parm);
            let mut req = RequestBuffers { count: 4, kind: CAPTURE, memory: MMAP, capabilities: 0, flags: 0, reserved: [0; 3] };
            call(fd, REQBUFS, &mut req)?;
            let mut cap = Capture { file, maps: Vec::new(), size: (fmt.pix.width, fmt.pix.height) };
            for index in 0..req.count {
                // SAFETY : idem.
                let mut b: Buffer = unsafe { std::mem::zeroed() };
                (b.index, b.kind, b.memory) = (index, CAPTURE, MMAP);
                call(fd, QUERYBUF, &mut b)?;
                // SAFETY : tampon du noyau décrit par QUERYBUF, partagé en lecture et écriture ; rendu dans Drop.
                let p = unsafe { mmap(std::ptr::null_mut(), b.length as usize, 3, 1, fd, b.offset as i64) };
                if p as isize == -1 {
                    return Err(io::Error::last_os_error());
                }
                cap.maps.push((p, b.length as usize));
                call(fd, QBUF, &mut b)?;
            }
            if cap.maps.is_empty() {
                return Err(io::Error::other("aucun tampon vidéo"));
            }
            let mut kind = CAPTURE as c_int;
            call(fd, STREAMON, &mut kind)?;
            Ok(cap)
        }

        /// Attend l'image suivante (3 s au plus) et la copie dans `out`.
        pub fn next(&mut self, out: &mut Vec<u8>) -> io::Result<()> {
            let fd = self.file.as_raw_fd();
            let mut p = PollFd { fd, events: 1, revents: 0 };
            // SAFETY : une structure valide, pour un descripteur ouvert.
            let r = unsafe { poll(&mut p, 1, 3000) };
            if r == 0 {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "pas d'image"));
            }
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    return self.next(out);
                }
                return Err(e);
            }
            // SAFETY : structure du noyau faite d'entiers.
            let mut b: Buffer = unsafe { std::mem::zeroed() };
            (b.kind, b.memory) = (CAPTURE, MMAP);
            call(fd, DQBUF, &mut b)?;
            let (ptr, len) = *self.maps.get(b.index as usize).ok_or_else(|| io::Error::other("tampon inconnu"))?;
            let n = (b.bytesused as usize).min(len);
            out.clear();
            // SAFETY : le noyau vient de remplir `n` octets de ce tampon, qui nous appartient jusqu'au QBUF.
            out.extend_from_slice(unsafe { std::slice::from_raw_parts(ptr as *const u8, n) });
            call(fd, QBUF, &mut b)
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            let mut kind = CAPTURE as c_int;
            let _ = call(self.file.as_raw_fd(), STREAMOFF, &mut kind);
            for &(p, len) in &self.maps {
                // SAFETY : zones obtenues par mmap dans `open`, plus utilisées ensuite.
                unsafe { munmap(p, len) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Les tailles et les numéros attendus par le noyau Linux 64 bits (videodev2.h).
    #[test]
    fn structures_du_noyau() {
        assert_eq!(std::mem::size_of::<Format>(), 208);
        assert_eq!(std::mem::size_of::<RequestBuffers>(), 20);
        assert_eq!(std::mem::size_of::<Buffer>(), 88);
        assert_eq!(std::mem::size_of::<StreamParm>(), 204);
        assert_eq!(std::mem::offset_of!(Buffer, offset), 64);
        assert_eq!(std::mem::offset_of!(Buffer, length), 72);
        assert_eq!(std::mem::offset_of!(Buffer, timestamp), 24);
        assert_eq!(
            [S_FMT, REQBUFS, QUERYBUF, QBUF, DQBUF, STREAMON, STREAMOFF, S_PARM],
            [0xC0D0_5605, 0xC014_5608, 0xC058_5609, 0xC058_560F, 0xC058_5611, 0x4004_5612, 0x4004_5613, 0xC0CC_5616]
        );
        assert_eq!(MJPG, 0x4750_4A4D);
    }
}
