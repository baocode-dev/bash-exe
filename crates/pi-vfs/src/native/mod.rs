//! Host filesystem operations. Everything here is synchronous: the facades
//! call it directly, without futures or boxing.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(not(windows))]
pub(crate) use std::fs::remove_file;
use std::{
	fs,
	future::{Future, ready},
	io,
	path::{Path, PathBuf},
};

#[cfg(unix)]
pub(crate) use self::unix::{
	access, allocated_size, chown, close, file_id, file_id_of, file_is_locked, file_metadata,
	file_set_permissions, file_set_times, fstat_fs, get_xattr, link_count, list_xattr, make_node,
	remove_xattr, set_dir_mode, set_permissions, set_times, set_xattr, stat_fs, symlink,
};
#[cfg(windows)]
pub(crate) use self::windows::{
	HandleInfo, access, allocated_size, chown, close, entry_metadata, entry_type, file_id,
	file_id_of, file_is_locked, file_metadata, file_set_permissions, file_set_times, find_fifo,
	fstat_fs, get_xattr, link_count, list_xattr, make_node, remove_file, remove_xattr, set_dir_mode,
	set_permissions, set_times, set_xattr, stat_fs, symlink,
};
use crate::{
	canonicalize::{Resolver, canonicalize},
	dir::ReadDir,
	error::not_a_directory,
	file::File,
	metadata::Metadata,
	names,
	options::{CanonicalizeOptions, OpenOptions},
	runtime::park_on,
};

pub(crate) fn open(path: &Path, options: &OpenOptions) -> io::Result<File> {
	#[cfg(windows)]
	if let Some(opened) = crate::proc::open(path, options.is_writable()) {
		return opened.map(File::from);
	}
	options.to_std().open(path).map(File::from)
}

// Windows path stats carry handle identity when the object can be opened for
// attribute queries, so identity comparisons (`same_file`, rotation detection)
// work the way the unix dev/ino pair does.
#[cfg(windows)]
pub(crate) fn metadata(path: &Path) -> io::Result<Metadata> {
	crate::proc::metadata(path, true).unwrap_or_else(|| windows::named_metadata(path, true))
}

#[cfg(windows)]
pub(crate) fn symlink_metadata(path: &Path) -> io::Result<Metadata> {
	crate::proc::metadata(path, false).unwrap_or_else(|| windows::named_metadata(path, false))
}

#[cfg(not(windows))]
pub(crate) fn metadata(path: &Path) -> io::Result<Metadata> {
	fs::metadata(path).map(Metadata::from)
}

#[cfg(not(windows))]
pub(crate) fn symlink_metadata(path: &Path) -> io::Result<Metadata> {
	fs::symlink_metadata(path).map(Metadata::from)
}

#[cfg(not(windows))]
pub(crate) fn entry_metadata(entry: &fs::DirEntry) -> io::Result<Metadata> {
	entry.metadata().map(Metadata::from)
}

#[cfg(not(windows))]
pub(crate) fn entry_type(entry: &fs::DirEntry) -> io::Result<crate::FileType> {
	entry.file_type().map(crate::FileType::from)
}

/// The target of the link at `path`, a host's spelling.
pub(crate) fn read_link(path: &Path) -> io::Result<PathBuf> {
	#[cfg(windows)]
	if let Some(target) = crate::proc::read_link(path) {
		return target;
	}
	fs::read_link(path)
}

pub(crate) fn read_dir(path: &Path) -> io::Result<ReadDir> {
	#[cfg(windows)]
	if let Some(entries) = crate::proc::read_dir(path) {
		return entries;
	}
	fs::read_dir(path).map(ReadDir::native)
}

pub(crate) fn create_dir(path: &Path, mode: Option<u32>, recursive: bool) -> io::Result<()> {
	let mut builder = fs::DirBuilder::new();
	builder.recursive(recursive);
	set_dir_mode(&mut builder, mode);
	builder.create(path)
}

/// Canonicalization steps against the host; every future is immediately
/// ready.
struct NativeResolver;

fn symlink_target(path: &Path) -> io::Result<Option<PathBuf>> {
	let path = &*names::file(path);
	if symlink_metadata(path)?.is_symlink() {
		read_link(path).map(|target| Some(names::from_host(target)))
	} else {
		Ok(None)
	}
}

fn require_dir(path: &Path) -> io::Result<()> {
	fs::metadata(names::file(path))?
		.is_dir()
		.ok_or_else(not_a_directory)
}

impl Resolver for NativeResolver {
	fn symlink_target(
		&self,
		path: &Path,
	) -> impl Future<Output = io::Result<Option<PathBuf>>> + Send {
		ready(symlink_target(path))
	}

	fn exists(&self, path: &Path) -> impl Future<Output = bool> + Send {
		ready(names::file(path).exists())
	}

	fn require_dir(&self, path: &Path) -> impl Future<Output = io::Result<()>> + Send {
		ready(require_dir(path))
	}
}

/// uucore-compatible canonicalization of a host path. Relative paths are
/// taken relative to the process working directory, as uucore does.
pub(crate) fn canonicalize_with(path: &Path, options: CanonicalizeOptions) -> io::Result<PathBuf> {
	let absolute;
	let path = if path.is_absolute() {
		path
	} else {
		absolute = std::env::current_dir()?.join(path);
		absolute.as_path()
	};
	park_on(canonicalize(&NativeResolver, path, &options))
}
