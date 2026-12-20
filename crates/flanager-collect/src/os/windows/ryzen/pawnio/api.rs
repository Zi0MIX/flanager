//! PawnIOLib 2.2.0 x64 ABI. Bind only pinned sensor modules and fixed
//! telemetry operations. No module, register or function comes from the network.
use std::path::Path;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::core::{HRESULT, HSTRING, PCSTR, s, w};

type Open = unsafe extern "system" fn(*mut HANDLE) -> HRESULT;
type Load = unsafe extern "system" fn(HANDLE, *const u8, usize) -> HRESULT;
type Execute = unsafe extern "system" fn(
    HANDLE,
    PCSTR,
    *const u64,
    usize,
    *mut u64,
    usize,
    *mut usize,
) -> HRESULT;
type Close = unsafe extern "system" fn(HANDLE) -> HRESULT;

pub(super) struct Module {
    handle: HANDLE,
    pci: HANDLE,
    execute: Execute,
    close: Close,
}

impl Module {
    pub fn open(dir: &Path) -> Result<Self, &'static str> {
        let module = dir.join("AMDFamily17.bin");
        Self::load(
            dir,
            &module,
            "dae74615761b78bdf064dfb3e136252ddcc6fc727d88f14738d0e5800d427a91",
        )
    }

    pub fn vermeer(dir: &Path) -> Option<Self> {
        let smu = Self::load(
            dir,
            &dir.join("RyzenSMU.bin"),
            "301d9ca397108e09f31bfbd5ac4c9bb4f352a5de68532c32db3ba7ddcde93450",
        )
        .ok()?;
        let [version, _] = smu.locked(|| smu.query(s!("ioctl_resolve_pm_table")))?;
        (version == super::vermeer::VERSION).then_some(smu)
    }

    fn load(dir: &Path, module: &Path, hash: &str) -> Result<Self, &'static str> {
        use crate::winsec::{Use, writable_by_users};
        let path = dir
            .join("PawnIOLib.dll")
            .canonicalize()
            .map_err(|_| "missing PawnIOLib.dll")?;
        if !matches!(writable_by_users(&path, Use::Executable), Ok(None)) {
            return Err("PawnIO must be installed in an administrator-protected directory");
        }
        super::super::verified(
            &path,
            "d71f62627d66983bb9f5b1c269f27bcd8c1b8a46e794377a6330f84c198f4443",
        )
        .ok_or("missing or unsupported PawnIOLib (expected 2.2.0 x64)")?;
        let bytes = super::super::verified(module, hash)
            .ok_or("missing or unsupported PawnIO sensor module (expected 0.2.12)")?;
        // SAFETY: pinned DLL in the machine install directory, retained until
        // worker exit. Signatures match PawnIOLib.h. The blob lives through load.
        unsafe {
            let dll = LoadLibraryExW(
                &HSTRING::from(path.as_os_str()),
                None,
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
            .map_err(|_| "cannot load PawnIOLib")?;
            macro_rules! bind {
                ($name:literal, $ty:ty) => {{
                    let proc = GetProcAddress(dll, s!($name)).ok_or("missing PawnIO export")?;
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(proc)
                }};
            }
            let open = bind!("pawnio_open", Open);
            let load = bind!("pawnio_load", Load);
            let mut reader = Self {
                handle: HANDLE::default(),
                pci: HANDLE::default(),
                execute: bind!("pawnio_execute", Execute),
                close: bind!("pawnio_close", Close),
            };
            open(&mut reader.handle)
                .ok()
                .map_err(|_| "cannot open PawnIO. Check driver and administrator access")?;
            load(reader.handle, bytes.as_ptr(), bytes.len())
                .ok()
                .map_err(|_| "PawnIO rejected the AMD module")?;
            reader.pci = CreateMutexW(None, false, w!("Global\\Access_PCI"))
                .map_err(|_| "cannot open PCI bus mutex")?;
            Ok(reader)
        }
    }

    fn read(&self, name: PCSTR, reg: u64) -> Option<u64> {
        let mut value = 0;
        let mut count = 0;
        // SAFETY: fixed NUL-terminated export names and one cell in and out.
        unsafe { (self.execute)(self.handle, name, &reg, 1, &mut value, 1, &mut count) }
            .ok()
            .ok()?;
        (count == 1).then_some(value)
    }

    pub fn msr(&self, reg: u64) -> Option<u64> {
        self.read(s!("ioctl_read_msr"), reg)
    }

    fn query<const N: usize>(&self, name: PCSTR) -> Option<[u64; N]> {
        let mut out = [0; N];
        let mut count = 0;
        // SAFETY: no inputs, fixed-size output buffer in 64-bit PawnIO cells.
        unsafe {
            (self.execute)(
                self.handle,
                name,
                std::ptr::null(),
                0,
                out.as_mut_ptr(),
                N,
                &mut count,
            )
        }
        .ok()
        .ok()?;
        (count == N).then_some(out)
    }

    fn locked<T>(&self, f: impl FnOnce() -> Option<T>) -> Option<T> {
        // SAFETY: shared PCI index/data cycles need mutual exclusion. Never
        // block monitoring on another reader, even if it dies mid-request.
        unsafe {
            if !matches!(
                WaitForSingleObject(self.pci, 10),
                WAIT_OBJECT_0 | WAIT_ABANDONED
            ) {
                return None;
            }
            let result = f();
            let _ = ReleaseMutex(self.pci);
            result
        }
    }

    fn smn(&self, reg: u64) -> Option<u32> {
        self.read(s!("ioctl_read_smn"), reg).map(|v| v as u32)
    }

    pub fn memory(&self) -> Option<[u32; 3]> {
        self.locked(|| Some([self.smn(0x50200)?, self.smn(0x50204)?, self.smn(0x50208)?]))
    }

    pub fn sensors(&self, zen3: bool) -> [Option<u32>; 4] {
        let mut values = self
            .locked(|| Some([0x59800, 0x5a008, 0x5a00c, 0x5a010].map(|reg| self.smn(reg))))
            .unwrap_or_default();
        if zen3 {
            values.swap(2, 3);
        }
        values
    }

    pub fn table(&self) -> Option<super::vermeer::Table> {
        self.locked(|| {
            self.query::<0>(s!("ioctl_update_pm_table"))?;
            let words = self.query::<{ super::vermeer::FIELDS / 2 }>(s!("ioctl_read_pm_table"))?;
            Some(std::array::from_fn(|i| {
                f32::from_bits((words[i / 2] >> ((i % 2) * 32)) as u32)
            }))
        })
    }
}

impl Drop for Module {
    fn drop(&mut self) {
        // SAFETY: owned handles, including partially initialized opens.
        unsafe {
            if !self.handle.is_invalid() {
                let _ = (self.close)(self.handle);
            }
            if !self.pci.is_invalid() {
                let _ = CloseHandle(self.pci);
            }
        }
    }
}
