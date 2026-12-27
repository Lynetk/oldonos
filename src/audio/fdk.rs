//! The AAC encoder of the system, Fraunhofer's libfdk-aac.so.2, if it is installed. It is not part of this program: it is loaded at
//! the start of the service, so the audio threads never wait for a disk. Without it there is ALAC instead.
//!
//! Only what is needed of its interface (aacenc_lib.h, the same in 2.0.2 and 2.0.3).
use std::ffi::{c_int, c_uint, c_void, CStr};
use std::ptr::{null, null_mut};
use std::sync::OnceLock;

const LIBRARY: &CStr = c"libfdk-aac.so.2";

type Handle = *mut c_void;

#[repr(C)]
struct Info {
    max_out_bytes: c_uint,
    max_ancillary_bytes: c_uint,
    in_fill_level: c_uint,
    channels: c_uint,
    frame_length: c_uint,
    delay: c_uint,
    delay_core: c_uint,
    config: [u8; 64],
    config_size: c_uint,
}

#[repr(C)]
struct Buffers {
    count: c_int,
    data: *mut *mut c_void,
    kinds: *mut c_int,
    sizes: *mut c_int, // bytes
    element_sizes: *mut c_int,
}

#[repr(C)]
struct InArgs {
    samples: c_int, // of all channels together
    ancillary_bytes: c_int,
}

#[repr(C)]
#[derive(Default)]
struct OutArgs {
    bytes: c_int,
    samples: c_int,
    ancillary_bytes: c_int,
    reservoir: c_int,
}

struct Library {
    open: unsafe extern "C" fn(*mut Handle, c_uint, c_uint) -> c_int,
    close: unsafe extern "C" fn(*mut Handle) -> c_int,
    set: unsafe extern "C" fn(Handle, c_int, c_uint) -> c_int,
    info: unsafe extern "C" fn(Handle, *mut Info) -> c_int,
    encode: unsafe extern "C" fn(Handle, *const Buffers, *const Buffers, *const InArgs, *mut OutArgs) -> c_int,
}

fn load() -> Option<Library> {
    // SAFETY: the library stays loaded for good, and the types are those of its header
    unsafe {
        let library = libc::dlopen(LIBRARY.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        if library.is_null() {
            return None;
        }
        let find = |name: &CStr| Some(libc::dlsym(library, name.as_ptr())).filter(|f| !f.is_null());
        Some(Library {
            open: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut Handle, c_uint, c_uint) -> c_int>(find(c"aacEncOpen")?),
            close: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut Handle) -> c_int>(find(c"aacEncClose")?),
            set: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Handle, c_int, c_uint) -> c_int>(find(c"aacEncoder_SetParam")?),
            info: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Handle, *mut Info) -> c_int>(find(c"aacEncInfo")?),
            encode: std::mem::transmute::<
                *mut c_void,
                unsafe extern "C" fn(Handle, *const Buffers, *const Buffers, *const InArgs, *mut OutArgs) -> c_int,
            >(find(c"aacEncEncode")?),
        })
    }
}

fn library() -> Option<&'static Library> {
    static LOADED: OnceLock<Option<Library>> = OnceLock::new();
    LOADED.get_or_init(load).as_ref()
}

/// The first call loads the library.
pub fn available() -> bool {
    library().is_some()
}

fn check(what: &str, code: c_int) -> Result<(), String> {
    if code == 0 { Ok(()) } else { Err(format!("{what}: error 0x{code:x}")) }
}

/// AAC-LC, stereo, raw frames, at a constant bit rate.
/// SBR is not named: AAC-LC has none, and the library of Fedora, which has it removed, refuses even to switch it off.
pub struct Encoder {
    library: &'static Library,
    handle: Handle,
    /// samples its first frames contain nothing of
    pub delay: usize,
}

// SAFETY: a handle may be used by any thread, one at a time
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new(rate: u32, bitrate: u32) -> Result<Self, String> {
        let library = library().ok_or("libfdk-aac.so.2 is not installed")?;
        let mut encoder = Encoder { library, handle: null_mut(), delay: 0 };
        // SAFETY: the handle is checked before it is used; an empty call of `encode` is how the settings take effect
        unsafe {
            check("open", (library.open)(&mut encoder.handle, 0, 2))?;
            for (what, parameter, value) in [
                ("object type", 0x0100, 2), // AAC-LC
                ("bit rate", 0x0101, bitrate),
                ("bit rate mode", 0x0102, 0), // constant
                ("sample rate", 0x0103, rate),
                ("transport", 0x0300, 0), // raw
                ("channels", 0x0106, 2),
            ] {
                check(what, (library.set)(encoder.handle, parameter, value))?;
            }
            check("start", (library.encode)(encoder.handle, null(), null(), null(), null_mut()))?;
            let mut info: Info = std::mem::zeroed();
            check("info", (library.info)(encoder.handle, &mut info))?;
            encoder.delay = info.delay as usize;
        }
        Ok(encoder)
    }

    /// One frame: 1024 samples of both channels -> its bytes in `out`
    pub fn encode(&mut self, pcm: &[i16], out: &mut [u8]) -> Result<usize, String> {
        let (mut input, mut input_kind, mut input_size, mut input_element) = (pcm.as_ptr() as *mut c_void, 0, size_of_val(pcm) as c_int, 2);
        let (mut output, mut output_kind, mut output_size, mut output_element) = (out.as_mut_ptr().cast(), 3, out.len() as c_int, 1);
        let from = Buffers { count: 1, data: &mut input, kinds: &mut input_kind, sizes: &mut input_size, element_sizes: &mut input_element };
        let to = Buffers { count: 1, data: &mut output, kinds: &mut output_kind, sizes: &mut output_size, element_sizes: &mut output_element };
        let (args, mut done) = (InArgs { samples: pcm.len() as c_int, ancillary_bytes: 0 }, OutArgs::default());
        // SAFETY: all pointers are valid during the call, and the sizes are those of the buffers
        check("encode", unsafe { (self.library.encode)(self.handle, &from, &to, &args, &mut done) })?;
        if done.bytes > 0 && done.samples as usize == pcm.len() { Ok(done.bytes as usize) } else { Err("no frame".into()) }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: it was opened by this library and is not used any more
            unsafe { (self.library.close)(&mut self.handle) };
        }
    }
}
