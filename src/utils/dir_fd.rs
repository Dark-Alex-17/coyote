//! File operations anchored on open directory handles, for trees another process can
//! change while the node works in them. Each call names one entry relative to an open
//! directory, never a path, so a directory swapped for a symlink after it was opened is
//! not followed. The libc calls are here so `mesh` keeps its `#![deny(unsafe_code)]`;
//! callers see only safe functions over `OwnedFd` and `File`.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr::NonNull;

const DIR_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;

/// The directory at `path`, opened to anchor the calls below. The path is resolved as
/// usual, links included, so it must name a directory only the node controls.
pub(crate) fn open_dir(path: &Path) -> io::Result<OwnedFd> {
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a path holds a NUL byte"))?;
    // SAFETY: `path` is NUL-terminated and outlives the call; the result is checked.
    owned(unsafe { libc::open(path.as_ptr(), DIR_FLAGS) })
}

/// The directory `name` in `dir`, refused when it is a symlink or not a directory.
pub(crate) fn open_dir_at(dir: BorrowedFd<'_>, name: &str) -> io::Result<OwnedFd> {
    open_dir_entry(dir, &entry_name(name)?)
}

/// Makes the directory `name` in `dir`, private to the owner. Anything already named
/// `name`, a symlink included, fails it with `AlreadyExists`.
pub(crate) fn make_dir_at(dir: BorrowedFd<'_>, name: &str) -> io::Result<()> {
    let name = entry_name(name)?;
    // SAFETY: `name` is NUL-terminated and outlives the call, and `dir` is open.
    check(unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) })
}

/// A new regular file `name` in `dir`, private to the owner and open for writing.
/// Anything already named `name`, a symlink included, fails it with `AlreadyExists`.
pub(crate) fn create_file_at(dir: BorrowedFd<'_>, name: &str) -> io::Result<File> {
    let name = entry_name(name)?;
    let flags =
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `name` is NUL-terminated and outlives the call, `dir` is open, and the mode
    // is passed as the promoted `c_uint` that `O_CREAT` reads from the variadic slot.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags,
            0o600 as libc::c_uint,
        )
    };
    owned(fd).map(File::from)
}

/// Removes the entry `name` in `dir` without following a link: a link or any other
/// non-directory is unlinked itself, and a directory is emptied entry by entry, each
/// subdirectory opened no-follow relative to its parent, then removed. A directory more
/// than `max_depth` levels deep, counting `name` as the first, or more than
/// `max_entries` entries in all fails the removal and leaves what it had not reached.
/// A missing `name` fails with `NotFound`.
pub(crate) fn remove_entry_at(
    dir: BorrowedFd<'_>,
    name: &str,
    max_depth: usize,
    max_entries: usize,
) -> io::Result<()> {
    let mut budget = max_entries;
    remove_entry(dir, &entry_name(name)?, max_depth, &mut budget)
}

fn remove_entry(
    dir: BorrowedFd<'_>,
    name: &CStr,
    depth_left: usize,
    budget: &mut usize,
) -> io::Result<()> {
    // A type read here can be stale by the unlink, but each call below refuses the other
    // type: unlinkat without AT_REMOVEDIR fails on a directory, the no-follow open fails
    // on a link, and AT_REMOVEDIR fails on anything but an empty directory.
    if !is_dir_entry(dir, name)? {
        return unlink_entry(dir, name, 0);
    }
    if depth_left == 0 {
        return Err(io::Error::other("a directory to remove is nested too deep"));
    }
    let child = open_dir_entry(dir, name)?;
    for entry in entry_names(child.as_fd(), budget)? {
        remove_entry(child.as_fd(), &entry, depth_left - 1, budget)?;
    }
    unlink_entry(dir, name, libc::AT_REMOVEDIR)
}

/// `name` as one directory entry: a path separator, `.` or `..` would let a call reach
/// outside the directory it is anchored on.
fn entry_name(name: &str) -> io::Result<CString> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a name is not one directory entry",
        ));
    }
    CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a name holds a NUL byte"))
}

fn open_dir_entry(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: `name` is NUL-terminated and outlives the call, and `dir` is open; the
    // result is checked.
    owned(unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            DIR_FLAGS | libc::O_NOFOLLOW,
        )
    })
}

fn is_dir_entry(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<bool> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `name` is NUL-terminated and outlives the call, `dir` is open, and `stat`
    // is writable space for one `stat`.
    check(unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })?;
    // SAFETY: fstatat returned 0, so it filled `stat`.
    let mode = unsafe { stat.assume_init() }.st_mode;
    Ok(mode & libc::S_IFMT == libc::S_IFDIR)
}

fn unlink_entry(dir: BorrowedFd<'_>, name: &CStr, flags: libc::c_int) -> io::Result<()> {
    // SAFETY: `name` is NUL-terminated and outlives the call, and `dir` is open.
    check(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) })
}

/// The names in `dir` other than `.` and `..`, each one taken from `budget`; running out
/// of budget is an error.
fn entry_names(dir: BorrowedFd<'_>, budget: &mut usize) -> io::Result<Vec<CString>> {
    let stream = DirStream::open(dir)?;
    let mut names = Vec::new();
    while let Some(name) = stream.next_name() {
        if name.as_c_str() == c"." || name.as_c_str() == c".." {
            continue;
        }
        if *budget == 0 {
            return Err(io::Error::other(
                "a directory to remove holds too many entries",
            ));
        }
        *budget -= 1;
        names.push(name);
    }
    Ok(names)
}

/// A `readdir` stream over a duplicate of a directory fd, so closing the stream leaves the
/// caller's fd open.
struct DirStream(NonNull<libc::DIR>);

impl DirStream {
    fn open(dir: BorrowedFd<'_>) -> io::Result<Self> {
        let raw = dir.try_clone_to_owned()?.into_raw_fd();
        // SAFETY: `raw` is an open directory fd that nothing else owns; on success the
        // stream owns it and closes it in `closedir`.
        match NonNull::new(unsafe { libc::fdopendir(raw) }) {
            Some(stream) => Ok(Self(stream)),
            None => {
                let err = io::Error::last_os_error();
                // SAFETY: fdopendir failed, so `raw` is still owned by nothing else.
                drop(unsafe { OwnedFd::from_raw_fd(raw) });
                Err(err)
            }
        }
    }

    /// The next entry's name. readdir reports its end and a read error the same way, so
    /// an error ends the listing early; the entries it missed then make the final
    /// `AT_REMOVEDIR` fail as not empty.
    fn next_name(&self) -> Option<CString> {
        // SAFETY: the stream stays open until drop, and only this value reads it.
        let entry = unsafe { libc::readdir(self.0.as_ptr()) };
        if entry.is_null() {
            return None;
        }
        // SAFETY: readdir returned a valid entry whose `d_name` is NUL-terminated and stays
        // valid until the next readdir on this stream; it is copied out before then.
        Some(unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_owned())
    }
}

impl Drop for DirStream {
    fn drop(&mut self) {
        // SAFETY: the stream came from fdopendir and is closed here only, once.
        unsafe { libc::closedir(self.0.as_ptr()) };
    }
}

fn owned(fd: RawFd) -> io::Result<OwnedFd> {
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just returned open by the kernel, and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::TempDir;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn write(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn dirs_and_files_are_made_new_and_private() {
        let tmp = TempDir::new("dir-fd-make");
        let root = open_dir(&tmp.path).unwrap();
        make_dir_at(root.as_fd(), "d").unwrap();
        let dir = open_dir_at(root.as_fd(), "d").unwrap();
        let mut file = create_file_at(dir.as_fd(), "f.txt").unwrap();
        file.write_all(b"staged").unwrap();

        assert_eq!(mode_of(&tmp.path.join("d")), 0o700);
        assert_eq!(mode_of(&tmp.path.join("d").join("f.txt")), 0o600);
        assert_eq!(
            fs::read_to_string(tmp.path.join("d").join("f.txt")).unwrap(),
            "staged"
        );
        let again = make_dir_at(root.as_fd(), "d").unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::AlreadyExists);
        let again = create_file_at(dir.as_fd(), "f.txt").unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn a_symlink_is_never_opened_made_or_written_through() {
        let tmp = TempDir::new("dir-fd-symlink");
        let outside = tmp.path.join("outside");
        fs::create_dir(&outside).unwrap();
        let session = tmp.path.join("session");
        fs::create_dir(&session).unwrap();
        symlink(&outside, session.join("link")).unwrap();
        symlink(outside.join("new.txt"), session.join("dangling")).unwrap();
        write(&session.join("file"), b"x");
        let root = open_dir(&session).unwrap();

        assert!(open_dir_at(root.as_fd(), "link").is_err());
        assert!(open_dir_at(root.as_fd(), "file").is_err());
        assert!(make_dir_at(root.as_fd(), "link").is_err());
        assert!(create_file_at(root.as_fd(), "link").is_err());
        assert!(create_file_at(root.as_fd(), "dangling").is_err());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    }

    #[test]
    fn a_name_that_is_not_one_entry_is_refused() {
        let tmp = TempDir::new("dir-fd-names");
        fs::create_dir(tmp.path.join("d")).unwrap();
        let dir = open_dir(&tmp.path.join("d")).unwrap();
        for name in ["", ".", "..", "../x", "a/b", "nul\0"] {
            let err = create_file_at(dir.as_fd(), name).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{name:?}");
            let err = remove_entry_at(dir.as_fd(), name, 4, 16).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{name:?}");
        }
        assert!(!tmp.path.join("x").exists());
    }

    #[test]
    fn a_tree_is_removed_without_following_the_links_in_it() {
        let tmp = TempDir::new("dir-fd-remove");
        let outside = tmp.path.join("outside");
        write(&outside.join("kept.txt"), b"kept");
        let tree = tmp.path.join("root").join("t");
        write(&tree.join("a.txt"), b"a");
        write(&tree.join("sub").join("b.txt"), b"b");
        symlink(&outside, tree.join("sub").join("out")).unwrap();
        symlink(outside.join("kept.txt"), tree.join("file-link")).unwrap();
        let root = open_dir(&tmp.path.join("root")).unwrap();

        remove_entry_at(root.as_fd(), "t", 4, 16).unwrap();

        assert!(fs::symlink_metadata(&tree).is_err());
        assert_eq!(
            fs::read_to_string(outside.join("kept.txt")).unwrap(),
            "kept"
        );
        let missing = remove_entry_at(root.as_fd(), "t", 4, 16).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_link_in_place_of_the_entry_is_removed_itself() {
        let tmp = TempDir::new("dir-fd-remove-link");
        let outside = tmp.path.join("outside");
        write(&outside.join("kept.txt"), b"kept");
        fs::create_dir(tmp.path.join("root")).unwrap();
        symlink(&outside, tmp.path.join("root").join("t")).unwrap();
        let root = open_dir(&tmp.path.join("root")).unwrap();

        remove_entry_at(root.as_fd(), "t", 4, 16).unwrap();

        assert!(fs::symlink_metadata(tmp.path.join("root").join("t")).is_err());
        assert!(outside.join("kept.txt").is_file());
    }

    #[test]
    fn removal_stops_past_the_depth_and_entry_caps() {
        let tmp = TempDir::new("dir-fd-remove-caps");
        let tree = tmp.path.join("root").join("t");
        write(&tree.join("d").join("d").join("f"), b"x");
        let root = open_dir(&tmp.path.join("root")).unwrap();
        assert!(remove_entry_at(root.as_fd(), "t", 2, 16).is_err());
        assert!(tree.join("d").join("d").join("f").is_file());
        remove_entry_at(root.as_fd(), "t", 3, 16).unwrap();
        assert!(!tree.exists());

        for n in 0..5 {
            write(&tree.join(format!("f{n}")), b"x");
        }
        assert!(remove_entry_at(root.as_fd(), "t", 1, 4).is_err());
        assert!(tree.is_dir());
        remove_entry_at(root.as_fd(), "t", 1, 5).unwrap();
        assert!(!tree.exists());
    }

    #[test]
    fn an_open_handle_keeps_working_in_its_dir_after_a_symlink_takes_its_name() {
        let tmp = TempDir::new("dir-fd-swap");
        let outside = tmp.path.join("outside");
        fs::create_dir(&outside).unwrap();
        let real = tmp.path.join("real");
        fs::create_dir(&real).unwrap();
        let dir = open_dir(&real).unwrap();
        let moved = tmp.path.join("moved");
        fs::rename(&real, &moved).unwrap();
        symlink(&outside, &real).unwrap();

        create_file_at(dir.as_fd(), "f.txt").unwrap();
        make_dir_at(dir.as_fd(), "sub").unwrap();
        assert!(moved.join("f.txt").is_file());
        remove_entry_at(dir.as_fd(), "sub", 4, 16).unwrap();
        remove_entry_at(dir.as_fd(), "f.txt", 4, 16).unwrap();

        assert_eq!(fs::read_dir(&moved).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    }
}
