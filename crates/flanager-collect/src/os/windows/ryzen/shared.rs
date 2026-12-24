//! Session 0 publishes one bounded, pagefile-backed snapshot. Clients can
//! read it and ring a demand bell. No command, PID or path crosses into SYSTEM.
use super::{Cached, HOLD, Monitor};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::time::{Duration, Instant};
use windows::Win32::{
    Foundation::{
        ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree,
        WAIT_OBJECT_0,
    },
    Security::{
        Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
            SE_KERNEL_OBJECT,
        },
        IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        SECURITY_ATTRIBUTES, WinLocalSystemSid,
    },
    System::{
        Memory::{
            CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS,
            MapViewOfFile, OpenFileMappingW, PAGE_READWRITE, UnmapViewOfFile,
        },
        SystemInformation::GetTickCount64,
        Threading::{CreateEventW, EVENT_MODIFY_STATE, OpenEventW, SetEvent, WaitForSingleObject},
    },
};
use windows::core::{PCWSTR, w};

const PAGE: PCWSTR = w!("Global\\Flanager.Sensors.v1");
const DEMAND: PCWSTR = w!("Global\\Flanager.Sensors.Demand.v1");
const WORDS: usize = 8192;
const SIZE: usize = WORDS * 8;
const READ_CONTROL: u32 = 0x20000;

struct View(MEMORY_MAPPED_VIEW_ADDRESS);
impl Drop for View {
    fn drop(&mut self) {
        // SAFETY: single owner of a successful mapping.
        unsafe {
            let _ = UnmapViewOfFile(self.0);
        }
    }
}

impl View {
    fn map(handle: &OwnedHandle, write: bool) -> Option<Self> {
        let mode = if write { FILE_MAP_WRITE } else { FILE_MAP_READ };
        // SAFETY: mapping is retained by the view, bounded by SIZE.
        let view = unsafe { MapViewOfFile(HANDLE(handle.as_raw_handle()), mode, 0, 0, SIZE) };
        if view.Value.is_null() {
            None
        } else {
            Some(Self(view))
        }
    }
    fn words(&self) -> &[AtomicU64] {
        // SAFETY: page-aligned, zero-initialized memory with only atomic
        // access. The borrowed view cannot outlive this mapping.
        unsafe { std::slice::from_raw_parts(self.0.Value.cast(), WORDS) }
    }
}

// One writer. A reader must observe the same even generation both before
// and after copying. Never block the desktop on an interrupted publisher.
fn publish(words: &[AtomicU64], id: u64, bytes: &[u8]) {
    let len = if bytes.len() <= SIZE - 24 {
        bytes.len()
    } else {
        0
    };
    words[0].fetch_add(1, SeqCst);
    words[1].store(id, SeqCst);
    words[2].store(len as u64, SeqCst);
    for (dst, chunk) in words[3..].iter().zip(bytes[..len].chunks(8)) {
        let mut word = [0; 8];
        word[..chunk.len()].copy_from_slice(chunk);
        dst.store(u64::from_ne_bytes(word), SeqCst);
    }
    words[0].fetch_add(1, SeqCst);
}

fn decode(words: &[AtomicU64], now: u64) -> Option<Cached> {
    let generation = words[0].load(SeqCst);
    if !generation.is_multiple_of(2) {
        return None;
    }
    let id = words[1].load(SeqCst);
    let len = words[2].load(SeqCst) as usize;
    let age = Duration::from_millis(now.checked_sub(id)?);
    if id == 0 || age > HOLD || !(1..=SIZE - 24).contains(&len) {
        return None;
    }
    let mut bytes = Vec::with_capacity(len + 7);
    for word in &words[3..3 + len.div_ceil(8)] {
        bytes.extend(word.load(SeqCst).to_ne_bytes());
    }
    if generation != words[0].load(SeqCst) {
        return None;
    }
    Some(Cached {
        id,
        at: Instant::now().checked_sub(age)?,
        sample: serde_json::from_slice(&bytes[..len]).ok()?,
    })
}

fn system_owned(handle: &OwnedHandle) -> bool {
    let mut owner = PSID::default();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: GetSecurityInfo supplies a descriptor with the owner SID
    // inside it. Check it before releasing the descriptor.
    unsafe {
        if GetSecurityInfo(
            HANDLE(handle.as_raw_handle()),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut sd),
        )
        .is_err()
        {
            return false;
        }
        let system = !owner.is_invalid() && IsWellKnownSid(owner, WinLocalSystemSid).as_bool();
        LocalFree(Some(HLOCAL(sd.0)));
        system
    }
}

pub(super) fn read() -> Option<Cached> {
    // SAFETY: both opens request only read/notify rights. Transfer handles
    // to RAII before any fallible operation. Verify both named objects.
    unsafe {
        let page = OwnedHandle::from_raw_handle(
            OpenFileMappingW(FILE_MAP_READ.0 | READ_CONTROL, false, PAGE)
                .ok()?
                .0,
        );
        let bell = OwnedHandle::from_raw_handle(
            OpenEventW(
                EVENT_MODIFY_STATE
                    | windows::Win32::System::Threading::SYNCHRONIZATION_ACCESS_RIGHTS(
                        READ_CONTROL,
                    ),
                false,
                DEMAND,
            )
            .ok()?
            .0,
        );
        if !system_owned(&page) || !system_owned(&bell) {
            return None;
        }
        let view = View::map(&page, false)?;
        SetEvent(HANDLE(bell.as_raw_handle())).ok()?;
        for _ in 0..3 {
            if let Some(cache) = decode(view.words(), GetTickCount64()) {
                return Some(cache);
            }
        }
    }
    Some(Cached::new("waiting for the local sensor service".into()))
}

fn create(event: bool) -> Result<OwnedHandle, String> {
    // Only SYSTEM may publish. Local interactive users get READ_CONTROL
    // plus SECTION_MAP_READ on the mapping or EVENT_MODIFY_STATE on the bell.
    let acl = if event {
        w!("O:SYD:P(A;;GA;;;SY)(A;;0x20002;;;IU)(A;;0x20002;;;BA)")
    } else {
        w!("O:SYD:P(A;;GA;;;SY)(A;;0x20004;;;IU)(A;;0x20004;;;BA)")
    };
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the OS copies the descriptor during creation. Check for an
    // existing name immediately and never write to a pre-created object.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(acl, SDDL_REVISION_1, &mut sd, None)
            .map_err(|e| e.to_string())?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let result = if event {
            CreateEventW(Some(&sa), false, false, DEMAND)
        } else {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                Some(&sa),
                PAGE_READWRITE,
                0,
                SIZE as u32,
                PAGE,
            )
        };
        let exists = GetLastError() == ERROR_ALREADY_EXISTS;
        LocalFree(Some(HLOCAL(sd.0)));
        let handle = OwnedHandle::from_raw_handle(result.map_err(|e| e.to_string())?.0);
        if exists {
            return Err("sensor publisher already exists".into());
        }
        Ok(handle)
    }
}

pub struct SensorService {
    _page: OwnedHandle,
    view: View,
    bell: OwnedHandle,
    reader: Option<Monitor>,
    last_request: Instant,
    sent: u64,
    retry_at: Instant,
}

impl SensorService {
    pub fn open() -> Result<Self, String> {
        let page = create(false)?;
        let view = View::map(&page, true).ok_or("cannot map sensor cache")?;
        Ok(Self {
            _page: page,
            view,
            bell: create(true)?,
            reader: None,
            last_request: Instant::now(),
            sent: 0,
            retry_at: Instant::now(),
        })
    }

    pub fn tick(&mut self) -> Result<Duration, String> {
        // SAFETY: zero-timeout test of our auto-reset event.
        if unsafe { WaitForSingleObject(HANDLE(self.bell.as_raw_handle()), 0) } == WAIT_OBJECT_0 {
            self.last_request = Instant::now();
            if self.reader.is_none() && Instant::now() >= self.retry_at {
                self.reader = Some(Monitor::spawn().unwrap_or_else(Monitor::failed_start));
                self.sent = 0;
            }
        }
        let Some(reader) = self.reader.as_mut() else {
            return Ok(Duration::from_secs(1));
        };
        if self.last_request.elapsed() > Duration::from_secs(15) {
            self.reader = None;
            publish(self.view.words(), 0, &[]);
            return Ok(Duration::from_secs(1));
        }
        // Never consult the shared cache from the publisher itself.
        if reader.child.is_some() {
            reader.summary(&mut Default::default());
        }
        let cache = reader.latest.lock();
        // A reading is published once, so that its age shows; a failure may
        // carry the id of the last reading.
        if self.sent != cache.id || (reader.child.is_none() && cache.sample.is_err()) {
            let bytes = serde_json::to_vec(&cache.sample).map_err(|e| e.to_string())?;
            // SAFETY: monotonic across sessions for this boot.
            let now = unsafe { GetTickCount64() };
            publish(self.view.words(), now, &bytes);
            self.sent = cache.id;
        }
        drop(cache);
        if reader.child.is_none() {
            // Keep the failure visible, then retry only on fresh demand.
            self.reader = None;
            self.retry_at = Instant::now() + super::RETRY;
            return Ok(Duration::from_secs(1));
        }
        Ok(Duration::from_millis(250))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dead_reader_releases_slot_and_backs_off_under_demand() {
        // Unnamed objects never touch the machine's live sensor service.
        // SAFETY: fresh handles owned by the test. View::map retains its mapping.
        let (page, bell) = unsafe {
            let page = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                SIZE as u32,
                None,
            )
            .unwrap();
            let bell = CreateEventW(None, false, false, None).unwrap();
            (
                OwnedHandle::from_raw_handle(page.0),
                OwnedHandle::from_raw_handle(bell.0),
            )
        };
        let mut service = SensorService {
            view: View::map(&page, true).unwrap(),
            _page: page,
            bell,
            reader: Some(Monitor {
                started: Instant::now(),
                child: None,
                retry_at: None,
                from_service: false,
                latest: std::sync::Arc::new(parking_lot::Mutex::new(Cached::new(
                    "reader failed".into(),
                ))),
            }),
            sent: 0,
            last_request: Instant::now(),
            retry_at: Instant::now(),
        };
        service.tick().unwrap();
        assert!(service.reader.is_none());
        assert!(service.retry_at > Instant::now());
        // SAFETY: our live event handle.
        unsafe { SetEvent(HANDLE(service.bell.as_raw_handle())).unwrap() };
        service.tick().unwrap();
        assert!(service.reader.is_none());
        // SAFETY: monotonic millisecond clock, no arguments.
        let cache = decode(service.view.words(), unsafe { GetTickCount64() }).unwrap();
        assert!(matches!(cache.sample, Err(e) if e == "reader failed"));
    }

    #[test]
    fn only_complete_observations_are_read_until_they_expire() {
        let words: Vec<_> = (0..WORDS).map(|_| AtomicU64::new(0)).collect();
        assert!(decode(&words, 42).is_none());
        let sample: super::super::Sample = Ok(Default::default());
        publish(&words, 100, &serde_json::to_vec(&sample).unwrap());
        assert_eq!(decode(&words, 1000).unwrap().id, 100);
        // Stale, which is for the reader to tell, but not expired.
        let hold = HOLD.as_millis() as u64;
        assert_eq!(decode(&words, 100 + hold).unwrap().id, 100);
        assert!(decode(&words, 101 + hold).is_none());
        assert!(decode(&words, 99).is_none());
        words[0].fetch_add(1, SeqCst);
        assert!(decode(&words, 1000).is_none());
        words[0].fetch_add(1, SeqCst);
        words[2].store(u64::MAX, SeqCst);
        assert!(decode(&words, 1000).is_none());
    }
}
