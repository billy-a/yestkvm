//! Puts files copied on the other PC on this PC's clipboard as virtual files.
//!
//! Explorer and other apps that accept virtual files read the list from
//! `FileGroupDescriptorW` and each file's contents from a `FileContents` stream. The streams
//! pull the bytes from the other PC only while the paste runs.
//!
//! The clipboard object lives on its own OLE thread, apart from the thread that syncs text
//! and images. Calls into the object and its streams run on that thread, one at a time, and a
//! stream read blocks it until the bytes arrive. The thread stays up as long as the other PC
//! may still be needed, because OLE drops what it put on the clipboard when the thread ends.

use crate::clipboard_files::{FileEntry, FileFetcher, FileManifest, RemoteFile};
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use windows::Win32::Foundation::{
    CLIPBRD_E_CANT_OPEN, DATA_S_SAMEFORMATETC, DV_E_DVASPECT, DV_E_FORMATETC, DV_E_LINDEX,
    E_INVALIDARG, E_NOTIMPL, ERROR_UNEXP_NET_ERR, FILETIME, GlobalFree, HGLOBAL, LPARAM,
    OLE_E_ADVISENOTSUPPORTED, S_OK, STG_E_ACCESSDENIED, STG_E_INVALIDFUNCTION,
    STG_E_INVALIDPOINTER, WPARAM,
};
use windows::Win32::System::Com::{
    CoTaskMemAlloc, DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IBindCtx, IDataObject,
    IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, ISequentialStream_Impl, IStream, IStream_Impl,
    LOCKTYPE, STATFLAG, STATFLAG_NONAME, STATSTG, STGC, STGMEDIUM, STGMEDIUM_0, STGTY_STREAM,
    STREAM_SEEK, STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET, TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{
    DROPEFFECT_COPY, OleInitialize, OleSetClipboard, OleUninitialize,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{
    CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, CFSTR_PREFERREDDROPEFFECT, FD_ATTRIBUTES,
    FD_FILESIZE, FD_PROGRESSUI, FD_UNICODE, FD_WRITESTIME, FILEDESCRIPTORW,
    IDataObjectAsyncCapability, IDataObjectAsyncCapability_Impl, SHCreateStdEnumFmtEtc,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
    TranslateMessage, WM_APP, WM_QUIT,
};
use windows::core::{BOOL, HRESULT, Interface, PWSTR, Ref, implement};

const WM_APP_VIRTUAL_FILES: u32 = WM_APP + 7;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;

#[link(name = "ole32")]
unsafe extern "system" {
    // The `windows` wrapper maps S_FALSE ("not ours") to Ok, so call it directly.
    #[link_name = "OleIsCurrentClipboard"]
    fn ole_is_current_clipboard(data: *mut core::ffi::c_void) -> HRESULT;
}

/// Owner of the OLE thread that puts the other PC's files on this PC's clipboard.
pub struct VirtualClipboard {
    /// `None` clears the clipboard, if it still holds files from here.
    manifests: flume::Sender<Option<FileManifest>>,
    thread_id: u32,
    worker: Option<JoinHandle<()>>,
}

impl VirtualClipboard {
    pub fn new(fetcher: Arc<FileFetcher>) -> Option<Self> {
        let (manifests, rx) = flume::unbounded();
        let (init_tx, init_rx) = flume::bounded(1);
        let worker = std::thread::Builder::new()
            .name("yestkvm-virtual-files".into())
            .spawn(move || run(&rx, &fetcher, &init_tx))
            .ok()?;
        match init_rx.recv() {
            Ok(thread_id) if thread_id != 0 => Some(Self {
                manifests,
                thread_id,
                worker: Some(worker),
            }),
            _ => {
                let _ = worker.join();
                None
            }
        }
    }

    /// Replaces this PC's clipboard with `manifest`. Returns at once; the OLE thread may be
    /// busy with a paste.
    pub fn set(&self, manifest: FileManifest) {
        self.send(Some(manifest));
    }

    /// Takes the other PC's files off the clipboard, unless something else was copied since.
    pub fn clear(&self) {
        self.send(None);
    }

    fn send(&self, manifest: Option<FileManifest>) {
        if self.manifests.send(manifest).is_ok() {
            // SAFETY: Wakes the OLE thread's message loop; it reads the channel afterwards.
            unsafe {
                let _ =
                    PostThreadMessageW(self.thread_id, WM_APP_VIRTUAL_FILES, WPARAM(0), LPARAM(0));
            }
        }
    }
}

impl Drop for VirtualClipboard {
    fn drop(&mut self) {
        // SAFETY: WM_QUIT ends the OLE thread's loop even inside a modal loop.
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Only one app can have the clipboard open, so try again for up to half a second.
fn with_clipboard_retry<T>(
    mut attempt: impl FnMut() -> windows::core::Result<T>,
) -> windows::core::Result<T> {
    for _ in 0..20 {
        match attempt() {
            Err(err) if err.code() == CLIPBRD_E_CANT_OPEN => {
                std::thread::sleep(Duration::from_millis(25));
            }
            result => return result,
        }
    }
    attempt()
}

#[derive(Clone, Copy)]
struct Formats {
    descriptor: u16,
    contents: u16,
    drop_effect: u16,
}

impl Formats {
    fn register() -> Self {
        // SAFETY: Registering clipboard formats has no preconditions.
        unsafe {
            Self {
                descriptor: RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW) as u16,
                contents: RegisterClipboardFormatW(CFSTR_FILECONTENTS) as u16,
                drop_effect: RegisterClipboardFormatW(CFSTR_PREFERREDDROPEFFECT) as u16,
            }
        }
    }
}

fn run(
    manifests: &flume::Receiver<Option<FileManifest>>,
    fetcher: &Arc<FileFetcher>,
    init: &flume::Sender<u32>,
) {
    // SAFETY: OLE setup for this thread, paired with `OleUninitialize` below.
    if unsafe { OleInitialize(None) }.is_err() {
        let _ = init.send(0);
        return;
    }
    let mut msg = MSG::default();
    // SAFETY: Creates this thread's message queue so posted messages are not lost.
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }
    // SAFETY: Plain thread id query.
    let _ = init.send(unsafe { GetCurrentThreadId() });

    let mut current: Option<IDataObject> = None;
    loop {
        // SAFETY: Message loop of this thread; OLE's clipboard window and COM calls need it.
        let status = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if status.0 <= 0 {
            break;
        }
        if !(msg.hwnd.is_invalid() && msg.message == WM_APP_VIRTUAL_FILES) {
            // SAFETY: Standard dispatch of a message this thread received.
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        // Read the channel after every message: a thread message posted while a modal
        // loop runs can be lost, the next message still gets here.
        while let Ok(manifest) = manifests.try_recv() {
            let Some(manifest) = manifest else {
                take_off_clipboard(current.take());
                continue;
            };
            let files = manifest.file_count();
            let object = virtual_files(manifest, Arc::clone(fetcher));
            // SAFETY: `object` is a complete IDataObject owned by this OLE thread.
            match with_clipboard_retry(|| unsafe { OleSetClipboard(&object) }) {
                Ok(()) => {
                    tracing::info!(files, "files from the other PC are on the clipboard");
                    current = Some(object);
                }
                Err(err) => {
                    tracing::warn!(%err, "could not put the other PC's files on the clipboard")
                }
            }
        }
    }

    take_off_clipboard(current);
    // SAFETY: Paired with the successful `OleInitialize` above.
    unsafe { OleUninitialize() };
}

fn take_off_clipboard(object: Option<IDataObject>) {
    let Some(object) = object else { return };
    // SAFETY: Only empties the clipboard when it still holds our object, so whatever the user
    // copied since stays.
    unsafe {
        if ole_is_current_clipboard(object.as_raw()) == S_OK {
            let _ = with_clipboard_retry(|| OleSetClipboard(None));
        }
    }
}

/// The other PC's files as a clipboard object. Create it on the OLE thread that will own it.
fn virtual_files(manifest: FileManifest, fetcher: Arc<FileFetcher>) -> IDataObject {
    VirtualFiles {
        manifest,
        fetcher,
        formats: Formats::register(),
        copying: AtomicBool::new(false),
    }
    .into()
}

#[implement(IDataObject, IDataObjectAsyncCapability)]
struct VirtualFiles {
    manifest: FileManifest,
    fetcher: Arc<FileFetcher>,
    formats: Formats,
    copying: AtomicBool,
}

enum Wanted<'a> {
    Descriptor,
    Contents(u32, &'a FileEntry),
    DropEffect,
}

impl VirtualFiles {
    fn wanted(&self, format: *const FORMATETC) -> Result<Wanted<'_>, HRESULT> {
        // SAFETY: COM callers pass a valid FORMATETC or null.
        let format = unsafe { format.as_ref() }.ok_or(E_INVALIDARG)?;
        if format.dwAspect != DVASPECT_CONTENT.0 {
            return Err(DV_E_DVASPECT);
        }
        let takes = |tymed: i32| format.tymed & tymed as u32 != 0;
        if format.cfFormat == self.formats.descriptor && takes(TYMED_HGLOBAL.0) {
            return Ok(Wanted::Descriptor);
        }
        if format.cfFormat == self.formats.drop_effect && takes(TYMED_HGLOBAL.0) {
            return Ok(Wanted::DropEffect);
        }
        if format.cfFormat == self.formats.contents && takes(TYMED_ISTREAM.0) {
            let index = u32::try_from(format.lindex).map_err(|_| DV_E_LINDEX)?;
            let entry = self
                .manifest
                .entries
                .get(index as usize)
                .filter(|e| !e.is_dir)
                .ok_or(DV_E_LINDEX)?;
            return Ok(Wanted::Contents(index, entry));
        }
        Err(DV_E_FORMATETC)
    }

    fn descriptor_bytes(&self) -> Vec<u8> {
        let entries = &self.manifest.entries;
        let item = size_of::<FILEDESCRIPTORW>();
        let mut out = vec![0u8; 4 + entries.len().max(1) * item];
        out[..4].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        for (i, entry) in entries.iter().enumerate() {
            let mut d = FILEDESCRIPTORW::default();
            let mut flags = FD_ATTRIBUTES.0 | FD_FILESIZE.0 | FD_PROGRESSUI.0 | FD_UNICODE.0;
            if entry.modified != 0 {
                flags |= FD_WRITESTIME.0;
                d.ftLastWriteTime = filetime(entry.modified);
            }
            d.dwFlags = flags as u32;
            d.dwFileAttributes = if entry.is_dir {
                FILE_ATTRIBUTE_DIRECTORY
            } else {
                FILE_ATTRIBUTE_NORMAL
            };
            d.nFileSizeHigh = (entry.size >> 32) as u32;
            d.nFileSizeLow = entry.size as u32;
            let name: Vec<u16> = entry.path.replace('/', "\\").encode_utf16().collect();
            let mut file_name = [0u16; 260];
            let len = name.len().min(file_name.len() - 1);
            file_name[..len].copy_from_slice(&name[..len]);
            d.cFileName = file_name;
            let at = 4 + i * item;
            // SAFETY: `out` holds `item` bytes at `at`; FILEDESCRIPTORW is packed plain data.
            unsafe {
                std::ptr::write_unaligned(
                    out[at..at + item].as_mut_ptr().cast::<FILEDESCRIPTORW>(),
                    d,
                );
            }
        }
        out
    }
}

fn filetime(ticks: u64) -> FILETIME {
    FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    }
}

fn hglobal_medium(bytes: &[u8]) -> windows::core::Result<STGMEDIUM> {
    // SAFETY: Allocates and fills a movable block; the receiver of the STGMEDIUM frees it.
    unsafe {
        let hglobal: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))?;
        let ptr = GlobalLock(hglobal);
        if ptr.is_null() {
            let _ = GlobalFree(Some(hglobal));
            return Err(windows::core::Error::from_thread());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
        let _ = GlobalUnlock(hglobal);
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: hglobal },
            pUnkForRelease: ManuallyDrop::new(None),
        })
    }
}

fn format(cf: u16, tymed: i32) -> FORMATETC {
    FORMATETC {
        cfFormat: cf,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: tymed as u32,
    }
}

impl IDataObject_Impl for VirtualFiles_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        match self.wanted(pformatetcin)? {
            Wanted::Descriptor => hglobal_medium(&self.descriptor_bytes()),
            Wanted::DropEffect => hglobal_medium(&DROPEFFECT_COPY.0.to_le_bytes()),
            Wanted::Contents(index, entry) => {
                let name = entry.path.rsplit('/').next().unwrap_or_default();
                let stream: IStream = RemoteStream {
                    file: Mutex::new(RemoteFile::new(
                        Arc::clone(&self.fetcher),
                        self.manifest.transfer_id,
                        index,
                        entry.size,
                    )),
                    name: name.encode_utf16().chain([0]).collect(),
                    modified: entry.modified,
                }
                .into();
                Ok(STGMEDIUM {
                    tymed: TYMED_ISTREAM.0 as u32,
                    u: STGMEDIUM_0 {
                        pstm: ManuallyDrop::new(Some(stream)),
                    },
                    pUnkForRelease: ManuallyDrop::new(None),
                })
            }
        }
    }

    fn GetDataHere(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *mut STGMEDIUM,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        match self.wanted(pformatetc) {
            Ok(_) => S_OK,
            // Asked with index -1 the question is whether there are any contents at all.
            // SAFETY: `wanted` got past its null check to return this error.
            Err(DV_E_LINDEX) if unsafe { (*pformatetc).lindex } == -1 => S_OK,
            Err(hr) => hr,
        }
    }

    fn GetCanonicalFormatEtc(
        &self,
        _pformatectin: *const FORMATETC,
        pformatetcout: *mut FORMATETC,
    ) -> HRESULT {
        // SAFETY: COM callers pass a writable FORMATETC or null.
        if let Some(out) = unsafe { pformatetcout.as_mut() } {
            out.ptd = std::ptr::null_mut();
        }
        DATA_S_SAMEFORMATETC
    }

    fn SetData(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *const STGMEDIUM,
        _frelease: BOOL,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> windows::core::Result<IEnumFORMATETC> {
        if dwdirection != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        let f = self.formats;
        // SAFETY: Copies the given formats into a new enumerator.
        unsafe {
            SHCreateStdEnumFmtEtc(&[
                format(f.descriptor, TYMED_HGLOBAL.0),
                format(f.contents, TYMED_ISTREAM.0),
                format(f.drop_effect, TYMED_HGLOBAL.0),
            ])
        }
    }

    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: Ref<IAdviseSink>,
    ) -> windows::core::Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _dwconnection: u32) -> windows::core::Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

/// Lets Explorer copy on a background thread, so its window stays usable during a paste.
impl IDataObjectAsyncCapability_Impl for VirtualFiles_Impl {
    fn SetAsyncMode(&self, _fdoopasync: BOOL) -> windows::core::Result<()> {
        Ok(())
    }

    fn GetAsyncMode(&self) -> windows::core::Result<BOOL> {
        Ok(true.into())
    }

    fn StartOperation(&self, _pbcreserved: Ref<IBindCtx>) -> windows::core::Result<()> {
        self.copying.store(true, Ordering::Release);
        Ok(())
    }

    fn InOperation(&self) -> windows::core::Result<BOOL> {
        Ok(self.copying.load(Ordering::Acquire).into())
    }

    fn EndOperation(
        &self,
        _hresult: HRESULT,
        _pbcreserved: Ref<IBindCtx>,
        _dweffects: u32,
    ) -> windows::core::Result<()> {
        self.copying.store(false, Ordering::Release);
        Ok(())
    }
}

/// One file's contents, read from the other PC as the reader asks for it.
#[implement(IStream)]
struct RemoteStream {
    file: Mutex<RemoteFile>,
    /// File name with its terminating zero, for `Stat`.
    name: Vec<u16>,
    modified: u64,
}

impl RemoteStream {
    fn read_into(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
        let mut file = self.file.lock().map_err(|_| STG_E_ACCESSDENIED)?;
        file.read_full(out).map_err(|err| {
            tracing::warn!(%err, "reading a file from the other PC failed");
            ERROR_UNEXP_NET_ERR.to_hresult()
        })
    }
}

impl ISequentialStream_Impl for RemoteStream_Impl {
    fn Read(&self, pv: *mut core::ffi::c_void, cb: u32, pcbread: *mut u32) -> HRESULT {
        if pv.is_null() {
            return STG_E_INVALIDPOINTER;
        }
        // SAFETY: The caller provides `cb` writable bytes at `pv`.
        let out = unsafe { std::slice::from_raw_parts_mut(pv.cast::<u8>(), cb as usize) };
        let (n, hr) = match self.read_into(out) {
            Ok(n) => (n, S_OK),
            Err(hr) => (0, hr),
        };
        // SAFETY: `pcbread` is null or writable, per ISequentialStream::Read.
        if let Some(read) = unsafe { pcbread.as_mut() } {
            *read = n as u32;
        }
        hr
    }

    fn Write(&self, _pv: *const core::ffi::c_void, _cb: u32, _pcbwritten: *mut u32) -> HRESULT {
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for RemoteStream_Impl {
    fn Seek(
        &self,
        dlibmove: i64,
        dworigin: STREAM_SEEK,
        plibnewposition: *mut u64,
    ) -> windows::core::Result<()> {
        let mut file = self.file.lock().map_err(|_| STG_E_ACCESSDENIED)?;
        let base = match dworigin {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => file.position(),
            STREAM_SEEK_END => file.size(),
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        let target = base
            .checked_add_signed(dlibmove)
            .ok_or(STG_E_INVALIDFUNCTION)?;
        file.seek_to(target);
        // SAFETY: `plibnewposition` is null or writable, per IStream::Seek.
        if let Some(out) = unsafe { plibnewposition.as_mut() } {
            *out = target;
        }
        Ok(())
    }

    fn SetSize(&self, _libnewsize: u64) -> windows::core::Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }

    fn CopyTo(
        &self,
        pstm: Ref<IStream>,
        cb: u64,
        pcbread: *mut u64,
        pcbwritten: *mut u64,
    ) -> windows::core::Result<()> {
        let target = pstm.ok()?;
        let mut buf = vec![0u8; 1 << 20];
        let (mut read, mut written) = (0u64, 0u64);
        while read < cb {
            let want = (cb - read).min(buf.len() as u64) as usize;
            let n = self.read_into(&mut buf[..want])?;
            if n == 0 {
                break;
            }
            read += n as u64;
            let mut put = 0u32;
            // SAFETY: Writes `n` initialized bytes from `buf` into the target stream.
            unsafe { target.Write(buf.as_ptr().cast(), n as u32, Some(&mut put)) }.ok()?;
            written += u64::from(put);
        }
        // SAFETY: Out pointers are null or writable, per IStream::CopyTo.
        unsafe {
            if let Some(out) = pcbread.as_mut() {
                *out = read;
            }
            if let Some(out) = pcbwritten.as_mut() {
                *out = written;
            }
        }
        Ok(())
    }

    fn Commit(&self, _grfcommitflags: &STGC) -> windows::core::Result<()> {
        Ok(())
    }

    fn Revert(&self) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn LockRegion(
        &self,
        _liboffset: u64,
        _cb: u64,
        _dwlocktype: &LOCKTYPE,
    ) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn UnlockRegion(
        &self,
        _liboffset: u64,
        _cb: u64,
        _dwlocktype: u32,
    ) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn Stat(&self, pstatstg: *mut STATSTG, grfstatflag: &STATFLAG) -> windows::core::Result<()> {
        // SAFETY: `pstatstg` is null or writable, per IStream::Stat.
        let stat = unsafe { pstatstg.as_mut() }.ok_or(STG_E_INVALIDPOINTER)?;
        let size = self.file.lock().map_err(|_| STG_E_ACCESSDENIED)?.size();
        *stat = STATSTG {
            r#type: STGTY_STREAM.0 as u32,
            cbSize: size,
            mtime: filetime(self.modified),
            ..Default::default()
        };
        if *grfstatflag != STATFLAG_NONAME {
            let bytes = self.name.len() * 2;
            // SAFETY: The caller frees the name with CoTaskMemFree.
            let ptr = unsafe { CoTaskMemAlloc(bytes) }.cast::<u16>();
            if !ptr.is_null() {
                // SAFETY: `ptr` has room for the whole name.
                unsafe { std::ptr::copy_nonoverlapping(self.name.as_ptr(), ptr, self.name.len()) };
                stat.pwcsName = PWSTR(ptr);
            }
        }
        Ok(())
    }

    fn Clone(&self) -> windows::core::Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}

#[cfg(test)]
mod tests {
    use super::{Formats, IDataObject, IDataObjectAsyncCapability, VirtualFiles};
    use crate::clipboard::{
        ClipboardPayload, ClipboardProvider, ClipboardSyncEngine, WindowsClipboardProvider,
        encode_rgba_png,
    };
    use crate::clipboard_files::tests::{TempDir, loopback, pattern};
    use crate::clipboard_files::{FILE_CHUNK, FileFetcher, FileServer, Outbox};
    use crate::file_link::FileLink;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINTL, WPARAM};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, CountClipboardFormats, EmptyClipboard, GetClipboardSequenceNumber,
        IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Ole::{DROPEFFECT, DROPEFFECT_COPY, IDropTarget, OleInitialize};
    use windows::Win32::System::StationsAndDesktops::{
        CreateDesktopW, CreateWindowStationW, DESKTOP_CONTROL_FLAGS, SetProcessWindowStation,
        SetThreadDesktop,
    };
    use windows::Win32::System::SystemServices::MK_LBUTTON;
    use windows::Win32::UI::Shell::{BHID_SFUIObject, IShellItem, SHCreateItemFromParsingName};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, HWND_MESSAGE, MSG,
        PM_REMOVE, PeekMessageW, RegisterClassW, WINDOW_EX_STYLE, WM_RENDERFORMAT, WNDCLASSW,
        WS_OVERLAPPED,
    };
    use windows::core::{AgileReference, HSTRING, Interface, w};

    const ALL_ACCESS: u32 = 0x1000_0000;

    /// Moves this process to a window station of its own. Each station has its own clipboard,
    /// so the test never touches what the user copied.
    fn use_private_clipboard() {
        // SAFETY: Runs before this process creates any window; the handles live until it exits.
        unsafe {
            let station = CreateWindowStationW(None, 0, ALL_ACCESS, None).expect("window station");
            SetProcessWindowStation(station).expect("switch window station");
            let desktop = CreateDesktopW(
                w!("Default"),
                None,
                None,
                DESKTOP_CONTROL_FLAGS(0),
                ALL_ACCESS,
                None,
            )
            .expect("desktop");
            SetThreadDesktop(desktop).expect("switch desktop");
        }
    }

    /// Runs this thread's messages until `done`, as an app's window thread would.
    fn pump_until(what: &str, mut done: impl FnMut() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "timed out: {what}"
            );
            let mut msg = MSG::default();
            // SAFETY: Plain message pump on this thread.
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn sequence() -> u32 {
        // SAFETY: Plain query.
        unsafe { GetClipboardSequenceNumber() }
    }

    /// Puts `object` on an OLE thread of its own, as `VirtualClipboard` does, and returns it
    /// for use from this thread.
    fn on_ole_thread(make: impl FnOnce() -> VirtualFiles + Send + 'static) -> IDataObject {
        let (tx, rx) = flume::bounded(1);
        std::thread::spawn(move || {
            // SAFETY: OLE setup and message loop of this helper thread, up until the test ends.
            unsafe {
                OleInitialize(None).expect("ole");
                let object: IDataObject = make().into();
                tx.send(AgileReference::new(&object).expect("agile reference"))
                    .expect("send");
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    DispatchMessageW(&msg);
                }
            }
        });
        rx.recv().expect("object").resolve().expect("resolve")
    }

    /// Pastes a tree of files with the shell's own copy code, which is what Explorer uses.
    /// The files are handed over directly: OLE does not share a private station's clipboard
    /// with background threads or other processes, not even for Windows' own file objects.
    #[test]
    #[ignore = "switches the whole process to a private window station, run it alone"]
    fn shell_pastes_files_from_the_other_pc() {
        use_private_clipboard();
        // SAFETY: OLE setup of the test thread.
        unsafe { OleInitialize(None) }.expect("ole");

        let src = TempDir::new("shell-src");
        let dst = TempDir::new("shell-dst");
        let album = src.0.join("album");
        std::fs::create_dir_all(album.join("empty folder")).unwrap();
        std::fs::create_dir_all(album.join("sub")).unwrap();
        let big = pattern(FILE_CHUNK as usize * 100 + 77, 11);
        std::fs::write(album.join("sub/big.bin"), &big).unwrap();
        std::fs::write(album.join("zero.txt"), b"").unwrap();
        let single = src.0.join("catatan é.txt");
        std::fs::write(&single, b"hello").unwrap();

        let grows = src.0.join("grows.log");
        let shrinks = src.0.join("shrinks.txt");
        std::fs::write(&grows, &big[..1000]).unwrap();
        std::fs::write(&shrinks, &big[..FILE_CHUNK as usize * 3]).unwrap();

        let lb = loopback(&[album, single.clone(), grows.clone(), shrinks.clone()]);
        std::fs::write(&grows, &big).unwrap();
        std::fs::write(&shrinks, b"less").unwrap();
        let (manifest, fetcher) = (lb.manifest.clone(), Arc::clone(&lb.fetcher));
        let data = on_ole_thread(move || VirtualFiles {
            manifest,
            fetcher,
            formats: Formats::register(),
            copying: AtomicBool::new(false),
        });
        // SAFETY: Standard shell calls on this OLE thread with live objects.
        unsafe {
            let item: IShellItem =
                SHCreateItemFromParsingName(&HSTRING::from(dst.0.as_path()), None).expect("folder");
            let target: IDropTarget = item
                .BindToHandler(None, &BHID_SFUIObject)
                .expect("drop target");
            let mut effect: DROPEFFECT = DROPEFFECT_COPY;
            target
                .DragEnter(&data, MK_LBUTTON, POINTL::default(), &mut effect)
                .expect("drag enter");
            assert_eq!(effect, DROPEFFECT_COPY, "the shell refused the files");
            target
                .Drop(&data, MK_LBUTTON, POINTL::default(), &mut effect)
                .expect("drop");
        }
        assert!(
            !dst.0.join("catatan é.txt").exists(),
            "the paste ran on the window's own thread"
        );
        let asynchronous: IDataObjectAsyncCapability = data.cast().expect("async interface");
        // SAFETY: Plain query on a live object.
        pump_until("the background copy", || {
            !unsafe { asynchronous.InOperation() }.unwrap().as_bool()
        });
        assert!(std::fs::read(dst.0.join("album/sub/big.bin")).unwrap() == big);
        assert_eq!(std::fs::read(dst.0.join("album/zero.txt")).unwrap(), b"");
        // As they are now, not as they were when they were copied.
        assert!(std::fs::read(dst.0.join("grows.log")).unwrap() == big);
        assert_eq!(std::fs::read(dst.0.join("shrinks.txt")).unwrap(), b"less");
        assert_eq!(
            std::fs::read(dst.0.join("catatan é.txt")).unwrap(),
            b"hello"
        );
        assert!(dst.0.join("album/empty folder").is_dir());
        let time = |p: &Path| std::fs::metadata(p).unwrap().modified().unwrap();
        assert_eq!(time(&single), time(&dst.0.join("catatan é.txt")));
    }

    /// Copies text the way Excel does: it is only written when someone asks for it, and that
    /// takes this app a second.
    fn copy_in_a_slow_app() {
        unsafe extern "system" fn slow_app(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            if msg == WM_RENDERFORMAT {
                std::thread::sleep(Duration::from_secs(1));
                let text: Vec<u8> = "slow"
                    .encode_utf16()
                    .chain([0])
                    .flat_map(u16::to_le_bytes)
                    .collect();
                let medium = super::hglobal_medium(&text).expect("hglobal");
                // SAFETY: Hands over a filled block, as the message asks for.
                unsafe { SetClipboardData(13, Some(HANDLE(medium.u.hGlobal.0))) }.expect("set");
                return LRESULT(0);
            }
            // SAFETY: Default handling.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        let (tx, rx) = flume::bounded(1);
        std::thread::spawn(move || {
            // SAFETY: A window and its messages on this thread, up until the test ends.
            unsafe {
                let class = WNDCLASSW {
                    lpfnWndProc: Some(slow_app),
                    lpszClassName: w!("yestkvm_slow_app"),
                    ..Default::default()
                };
                RegisterClassW(&raw const class);
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class.lpszClassName,
                    None,
                    WS_OVERLAPPED,
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    None,
                    None,
                )
                .expect("window");
                super::with_clipboard_retry(|| OpenClipboard(Some(hwnd))).expect("open");
                EmptyClipboard().expect("empty");
                let _ = SetClipboardData(13, None);
                CloseClipboard().expect("close");
                tx.send(()).expect("send");
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    DispatchMessageW(&msg);
                }
            }
        });
        rx.recv().expect("copied");
    }

    #[test]
    #[ignore = "switches the whole process to a private window station, run it alone with --release"]
    fn slow_apps_and_screenshots_do_not_hold_up_the_session() {
        use_private_clipboard();
        let provider = WindowsClipboardProvider::new();
        let mut engine = ClipboardSyncEngine::default();
        // Like the session loop, and returns what is sent and the longest step.
        let mut sync = |what: &str| {
            let started = Instant::now();
            let mut longest = Duration::ZERO;
            loop {
                assert!(started.elapsed() < Duration::from_secs(10), "{what}");
                let step = Instant::now();
                let sent = engine.poll_local_changes(&provider).expect("poll");
                longest = longest.max(step.elapsed());
                if !sent.is_empty() {
                    println!("{what}: {:?}, longest step {longest:?}", started.elapsed());
                    assert!(longest < Duration::from_millis(40), "{what}: {longest:?}");
                    return sent;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        copy_in_a_slow_app();
        assert_eq!(sync("slow app").len(), 2);

        // A whole screen, as the Print Screen key copies it.
        let (w, h) = (2560, 1600);
        let mut pixels = pattern(w * h * 4, 5);
        for (i, byte) in pixels.iter_mut().enumerate() {
            // Mostly flat, or it would be larger than what is sent.
            if i % 4 == 3 || (i / 4 / w) % 4 != 0 {
                *byte = 255;
            }
        }
        let png = encode_rgba_png(w as u32, h as u32, &pixels).expect("png");
        provider
            .write(&ClipboardPayload::Png(png.clone()))
            .expect("write");
        let sent = sync("screenshot");

        // And on the PC where it arrives.
        let mut there = ClipboardSyncEngine::default();
        let mut longest = Duration::ZERO;
        for msg in &sent {
            let step = Instant::now();
            there.handle_remote_message(msg, &provider).expect("apply");
            longest = longest.max(step.elapsed());
        }
        println!("arrives: longest step {longest:?}");
        assert!(longest < Duration::from_millis(40), "{longest:?}");
        pump_until("the screenshot", || {
            there.poll_local_changes(&provider).expect("poll");
            there.received_count() == 1
        });
        assert!(provider.read() == Ok(Some(ClipboardPayload::Png(png))));
    }

    #[test]
    #[ignore = "switches the whole process to a private window station, run it alone"]
    fn clipboard_holds_the_files_until_disconnect() {
        use_private_clipboard();
        let src = TempDir::new("clip-src");
        let single = src.0.join("a.txt");
        std::fs::write(&single, b"hello").unwrap();

        let paste_through = |fetcher: &Arc<FileFetcher>| {
            let server = FileServer::new(Outbox::default());
            let link = FileLink::with_parts(Outbox::default(), server, Arc::clone(fetcher));
            let link = Arc::new(link);
            let provider = WindowsClipboardProvider::with_file_paste(Arc::clone(&link));
            (link, provider)
        };
        let lb = loopback(std::slice::from_ref(&single));
        let (link, provider) = paste_through(&lb.fetcher);
        let before = sequence();
        provider
            .write(&ClipboardPayload::RemoteFiles(lb.manifest.clone()))
            .expect("write");
        pump_until("files on the clipboard", || sequence() != before);
        // SAFETY: Plain query.
        pump_until("the file list", || unsafe {
            IsClipboardFormatAvailable(u32::from(Formats::register().descriptor)).is_ok()
        });
        assert_eq!(
            provider.read(),
            Ok(None),
            "would be sent back to the other PC"
        );

        // They stay while the connection may come back, and go when it does not.
        drop(provider);
        // SAFETY: Plain queries.
        assert_ne!(unsafe { CountClipboardFormats() }, 0);
        link.close();
        pump_until("an empty clipboard", || {
            (unsafe { CountClipboardFormats() }) == 0
        });

        // But it leaves alone what the user copied in the meantime.
        let lb = loopback(std::slice::from_ref(&single));
        let (link, provider) = paste_through(&lb.fetcher);
        let before = sequence();
        provider
            .write(&ClipboardPayload::RemoteFiles(lb.manifest.clone()))
            .expect("write");
        pump_until("files on the clipboard", || sequence() != before);
        provider
            .write(&ClipboardPayload::Text("newer".into()))
            .expect("write text");
        drop((provider, link));
        let provider = WindowsClipboardProvider::new();
        assert_eq!(
            provider.read(),
            Ok(Some(ClipboardPayload::Text("newer".into())))
        );

        // Files copied in Explorer are read as paths.
        let mut drop_files = vec![0u8; 20];
        drop_files[0] = 20; // DROPFILES.pFiles
        drop_files[16] = 1; // DROPFILES.fWide
        for unit in single.to_str().unwrap().encode_utf16().chain([0, 0]) {
            drop_files.extend_from_slice(&unit.to_le_bytes());
        }
        let medium = super::hglobal_medium(&drop_files).expect("hglobal");
        // SAFETY: Hands a filled CF_HDROP block to the clipboard.
        unsafe {
            super::with_clipboard_retry(|| OpenClipboard(None)).expect("open");
            EmptyClipboard().expect("empty");
            SetClipboardData(
                15,
                Some(windows::Win32::Foundation::HANDLE(medium.u.hGlobal.0)),
            )
            .expect("set");
            CloseClipboard().expect("close");
        }
        assert_eq!(
            provider.read(),
            Ok(Some(ClipboardPayload::Files(vec![single])))
        );
    }
}
