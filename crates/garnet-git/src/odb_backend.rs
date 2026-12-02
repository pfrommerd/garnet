//! A libgit2 object-database backend that reads objects from the store.
//!
//! The `git2` crate has no safe API for custom backends, so this implements
//! libgit2's `git_odb_backend` vtable directly. The backend is read-only:
//! packs received by a fetch go to the scratch repository's own pack backend
//! and are imported into the store afterwards.

use std::ffi::CString;
use std::os::raw::c_int;
use std::os::raw::c_void;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;

use garnet_store::gitfmt::OID_LEN;
use garnet_store::gitfmt::Oid;
use garnet_store::odb::Kind;
use garnet_store::odb::Odb;
use git2::Binding as _;
use libgit2_sys as raw;

/// Priority below libgit2's built-in loose (1) and pack (2) backends, so a
/// freshly fetched pack is consulted before the store is asked over the
/// network.
const PRIORITY: c_int = 0;

#[repr(C)]
struct StoreBackend {
    // Must be first: libgit2 hands us back a pointer to this field.
    parent: raw::git_odb_backend,
    odb: Arc<Odb>,
}

fn kind_to_raw(kind: Kind) -> raw::git_object_t {
    match kind {
        Kind::Commit => raw::GIT_OBJECT_COMMIT,
        Kind::Tree => raw::GIT_OBJECT_TREE,
        Kind::Blob => raw::GIT_OBJECT_BLOB,
    }
}

unsafe fn oid_from_raw(oid: *const raw::git_oid) -> Oid {
    let mut out = [0; OID_LEN];
    out.copy_from_slice(unsafe { &(&(*oid).id)[..OID_LEN] });
    out
}

fn set_error(message: &str) {
    let message = CString::new(message.replace('\0', " ")).unwrap();
    unsafe {
        raw::git_error_set_str(raw::GIT_ERROR_ODB as c_int, message.as_ptr());
    }
}

/// Runs `f`, converting errors and panics into libgit2 error codes.
fn guard<T>(what: &str, f: impl FnOnce() -> Result<Option<T>, String>) -> Result<T, c_int> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(Some(value))) => Ok(value),
        Ok(Ok(None)) => Err(raw::GIT_ENOTFOUND),
        Ok(Err(message)) => {
            set_error(&format!("garnet store {what}: {message}"));
            Err(raw::GIT_ERROR)
        }
        Err(_) => {
            set_error(&format!("garnet store {what}: panic"));
            Err(raw::GIT_ERROR)
        }
    }
}

extern "C" fn read(
    data_out: *mut *mut c_void,
    len_out: *mut libc::size_t,
    type_out: *mut raw::git_object_t,
    backend: *mut raw::git_odb_backend,
    oid: *const raw::git_oid,
) -> c_int {
    let this = unsafe { &*(backend as *const StoreBackend) };
    let id = unsafe { oid_from_raw(oid) };
    let result = guard("read", || {
        pollster::block_on(this.odb.read_git(&id)).map_err(|err| format!("{err:#}"))
    });
    match result {
        Ok((kind, data)) => unsafe {
            let buf = raw::git_odb_backend_data_alloc(backend, data.len());
            if buf.is_null() {
                return raw::GIT_ERROR;
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), buf as *mut u8, data.len());
            *data_out = buf;
            *len_out = data.len();
            *type_out = kind_to_raw(kind);
            0
        },
        Err(code) => code,
    }
}

extern "C" fn read_header(
    len_out: *mut libc::size_t,
    type_out: *mut raw::git_object_t,
    backend: *mut raw::git_odb_backend,
    oid: *const raw::git_oid,
) -> c_int {
    let this = unsafe { &*(backend as *const StoreBackend) };
    let id = unsafe { oid_from_raw(oid) };
    let result = guard("read header", || {
        pollster::block_on(this.odb.read_header(&id)).map_err(|err| format!("{err:#}"))
    });
    match result {
        Ok((kind, size)) => unsafe {
            *len_out = size as libc::size_t;
            *type_out = kind_to_raw(kind);
            0
        },
        Err(code) => code,
    }
}

extern "C" fn exists(backend: *mut raw::git_odb_backend, oid: *const raw::git_oid) -> c_int {
    let this = unsafe { &*(backend as *const StoreBackend) };
    let id = unsafe { oid_from_raw(oid) };
    let result = guard("exists", || {
        pollster::block_on(this.odb.contains(&id))
            .map(Some)
            .map_err(|err| format!("{err:#}"))
    });
    match result {
        Ok(true) => 1,
        // libgit2 treats any non-positive value as "not here".
        Ok(false) | Err(_) => 0,
    }
}

extern "C" fn free(backend: *mut raw::git_odb_backend) {
    drop(unsafe { Box::from_raw(backend as *mut StoreBackend) });
}

/// Adds a backend to `repo`'s object database that serves objects from the
/// store.
pub fn attach(repo: &git2::Repository, odb: Arc<Odb>) -> Result<(), git2::Error> {
    let git_odb = repo.odb()?;
    let mut backend = Box::new(StoreBackend {
        parent: unsafe { std::mem::zeroed() },
        odb,
    });
    unsafe {
        let rc = raw::git_odb_init_backend(&mut backend.parent, raw::GIT_ODB_BACKEND_VERSION);
        if rc < 0 {
            return Err(git2::Error::last_error(rc));
        }
    }
    backend.parent.read = Some(read);
    backend.parent.read_header = Some(read_header);
    backend.parent.exists = Some(exists);
    backend.parent.free = Some(free);
    let ptr = Box::into_raw(backend);
    unsafe {
        let rc =
            raw::git_odb_add_backend(git_odb.raw(), ptr as *mut raw::git_odb_backend, PRIORITY);
        if rc < 0 {
            // libgit2 did not take ownership.
            drop(Box::from_raw(ptr));
            return Err(git2::Error::last_error(rc));
        }
    }
    Ok(())
}
