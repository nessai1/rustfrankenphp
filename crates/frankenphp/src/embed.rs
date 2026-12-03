//! Embedded PHP applications, port of upstream `embed.go`: a tar archive
//! compiled into the binary is extracted to a private directory at startup.
//!
//! The default directory, `$TMPDIR/frankenphp_<uid>_<checksum>`, is
//! predictable by other local users, so an existing one is only reused when
//! the current user owns it (GHSA-6q3j-62j9-f9hh), and extraction happens in a
//! temporary directory renamed into place.

use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use parking_lot::RwLock;

use crate::error::Error;

struct Embedded {
	path: PathBuf,
	custom: bool,
}

static EMBEDDED: RwLock<Option<Embedded>> = RwLock::new(None);

/// Path of the extracted embedded application, if any.
pub fn embedded_app_path() -> Option<PathBuf> {
	EMBEDDED.read().as_ref().map(|e| e.path.clone())
}

/// Extracts an embedded application.
///
/// With `custom_path`, the archive is extracted there (existing files are
/// kept, so the directory must only be writable by the current user);
/// otherwise to `$TMPDIR/frankenphp_<uid>_<checksum>`. Returns the path.
pub fn extract_embedded_app(archive: &[u8], checksum: &str, custom_path: Option<PathBuf>) -> Result<PathBuf, Error> {
	let (path, custom) = match custom_path {
		Some(path) => (path, true),
		None => {
			// SAFETY: geteuid has no preconditions.
			let uid = unsafe { libc::geteuid() };
			let path = std::env::temp_dir().join(format!("frankenphp_{uid}_{checksum}"));
			prepare_default_path(archive, &path)?;
			(path, false)
		}
	};

	if let Err(e) = untar(archive, &path) {
		if custom {
			let _ = fs::remove_dir_all(&path);
		}
		return Err(e);
	}

	*EMBEDDED.write() = Some(Embedded {
		path: path.clone(),
		custom,
	});
	Ok(path)
}

/// Deletes an application extracted to a custom path. Call it at process exit
/// only: shutdown also runs on reloads.
pub fn remove_embedded_app() {
	if let Some(embedded) = &*EMBEDDED.read()
		&& embedded.custom
	{
		let _ = fs::remove_dir_all(&embedded.path);
	}
}

fn config_error(message: String) -> Error {
	Error::Config(message)
}

fn io_error(context: &Path, e: io::Error) -> Error {
	Error::Config(format!("{}: {e}", context.display()))
}

/// Makes sure that `dir` is a private directory containing the app.
pub(crate) fn prepare_default_path(archive: &[u8], dir: &Path) -> Result<(), Error> {
	let parent = dir.parent().unwrap_or(Path::new("/"));
	check_parent(parent)?;

	match fs::symlink_metadata(dir) {
		Ok(metadata) => return reuse_path(dir, &metadata),
		Err(e) if e.kind() == io::ErrorKind::NotFound => {}
		Err(e) => return Err(io_error(dir, e)),
	}

	// Extract next to the final path and rename, so concurrent processes never see a partial app.
	let tmp = make_temp_dir(parent, dir.file_name().and_then(|n| n.to_str()).unwrap_or("app"))?;
	if let Err(e) = extract_into_empty(archive, &tmp) {
		let _ = fs::remove_dir_all(&tmp);
		return Err(e);
	}

	if let Err(e) = fs::rename(&tmp, dir) {
		let _ = fs::remove_dir_all(&tmp);
		return match fs::symlink_metadata(dir) {
			Ok(metadata) => reuse_path(dir, &metadata),
			Err(_) => Err(io_error(dir, e)),
		};
	}

	Ok(())
}

fn make_temp_dir(parent: &Path, prefix: &str) -> Result<PathBuf, Error> {
	for attempt in 0..100u32 {
		let nanos = SystemTime::now()
			.duration_since(SystemTime::UNIX_EPOCH)
			.map(|d| d.subsec_nanos())
			.unwrap_or_default();
		let candidate = parent.join(format!("{prefix}.tmp{}{nanos}{attempt}", std::process::id()));
		match fs::create_dir(&candidate) {
			Ok(()) => return Ok(candidate),
			Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
			Err(e) => return Err(io_error(&candidate, e)),
		}
	}
	Err(config_error(format!("cannot create a temporary directory in {}", parent.display())))
}

fn extract_into_empty(archive: &[u8], dir: &Path) -> Result<(), Error> {
	restrict(dir)?;
	// untar keeps existing files: refuse anything planted before the directory was restricted.
	if fs::read_dir(dir).map_err(|e| io_error(dir, e))?.next().is_some() {
		return Err(config_error(format!("embedded app path {:?} is not empty", dir.display())));
	}
	untar(archive, dir)
}

fn reuse_path(dir: &Path, metadata: &fs::Metadata) -> Result<(), Error> {
	if !metadata.is_dir() {
		return Err(config_error(format!("embedded app path {:?} must be a directory", dir.display())));
	}
	// SAFETY: geteuid has no preconditions.
	if metadata.uid() != unsafe { libc::geteuid() } {
		return Err(config_error(format!(
			"embedded app path {:?} must be owned by the current user",
			dir.display()
		)));
	}
	restrict(dir)
}

fn restrict(dir: &Path) -> Result<(), Error> {
	fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| io_error(dir, e))
}

/// Rejects parents where other users could swap the app directory.
fn check_parent(parent: &Path) -> Result<(), Error> {
	let metadata = fs::metadata(parent).map_err(|e| io_error(parent, e))?;
	let mode = metadata.mode();
	let sticky = mode & 0o1000 != 0;
	if mode & 0o022 != 0 && !sticky {
		return Err(config_error(format!(
			"embedded app parent directory {:?} must not be writable by group or others without the sticky bit",
			parent.display()
		)));
	}
	Ok(())
}

fn is_local(name: &Path) -> bool {
	!name.as_os_str().is_empty()
		&& name.components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// Writes the archive into `dir`; existing regular files are kept.
pub(crate) fn untar(archive: &[u8], dir: &Path) -> Result<(), Error> {
	let started = SystemTime::now();
	let mut reader = tar::Archive::new(archive);
	let entries = reader.entries().map_err(|e| config_error(format!("tar error: {e}")))?;

	for entry in entries {
		let mut entry = entry.map_err(|e| config_error(format!("tar error: {e}")))?;
		let header = entry.header().clone();
		let entry_type = header.entry_type();

		if entry_type == tar::EntryType::XGlobalHeader || entry_type == tar::EntryType::XHeader {
			continue;
		}

		let name = entry.path().map_err(|e| config_error(format!("tar error: {e}")))?.into_owned();
		if !is_local(&name) {
			return Err(config_error(format!("tar file contained invalid name {:?}", name.display())));
		}

		let target = dir.join(&name);
		let mode = header.mode().unwrap_or(0o644) & 0o777;

		match entry_type {
			tar::EntryType::Regular | tar::EntryType::Continuous => {
				if let Some(parent) = target.parent() {
					fs::create_dir_all(parent).map_err(|e| io_error(parent, e))?;
				}
				if target.exists() {
					continue;
				}

				let mut content = Vec::new();
				entry.read_to_end(&mut content).map_err(|e| io_error(&target, e))?;
				fs::write(&target, &content).map_err(|e| io_error(&target, e))?;
				fs::set_permissions(&target, fs::Permissions::from_mode(mode)).map_err(|e| io_error(&target, e))?;

				// Clamp modification times at the current time.
				if let Ok(mtime) = header.mtime() {
					let mtime = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(mtime);
					let mtime = mtime.min(started);
					let _ = fs::File::options().write(true).open(&target).and_then(|f| f.set_modified(mtime));
				}
			}
			tar::EntryType::Directory => {
				fs::create_dir_all(&target).map_err(|e| io_error(&target, e))?;
				fs::set_permissions(&target, fs::Permissions::from_mode(mode | 0o700))
					.map_err(|e| io_error(&target, e))?;
			}
			// Symlinks are ignored, like upstream.
			tar::EntryType::Symlink | tar::EntryType::Link => {}
			other => {
				return Err(config_error(format!(
					"tar file entry {} contained unsupported file type {other:?}",
					name.display()
				)));
			}
		}
	}

	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	fn archive(files: &[(&str, &str)]) -> Vec<u8> {
		let mut builder = tar::Builder::new(Vec::new());
		let mut dir = tar::Header::new_gnu();
		dir.set_entry_type(tar::EntryType::Directory);
		dir.set_mode(0o755);
		dir.set_size(0);
		builder.append_data(&mut dir, "public/", io::empty()).unwrap();
		for (name, content) in files {
			let mut header = tar::Header::new_gnu();
			header.set_mode(0o644);
			header.set_size(content.len() as u64);
			builder.append_data(&mut header, name, content.as_bytes()).unwrap();
		}
		builder.into_inner().unwrap()
	}

	fn temp_dir(name: &str) -> PathBuf {
		let dir = std::env::temp_dir().join(format!("frankenphp-embed-{name}-{}", std::process::id()));
		let _ = fs::remove_dir_all(&dir);
		fs::create_dir_all(&dir).unwrap();
		fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
		dir
	}

	#[test]
	fn extracts_and_reuses() {
		let app = archive(&[("public/index.php", "<?php echo 'ok';")]);
		let parent = temp_dir("reuse");
		let path = parent.join("app");

		prepare_default_path(&app, &path).unwrap();
		assert!(path.join("public/index.php").exists());
		prepare_default_path(&app, &path).unwrap();
		untar(&app, &path).unwrap();
		assert_eq!(fs::read_to_string(path.join("public/index.php")).unwrap(), "<?php echo 'ok';");
		let _ = fs::remove_dir_all(&parent);
	}

	#[test]
	fn concurrent_extraction() {
		let app = archive(&[("public/index.php", "<?php echo 'ok';")]);
		let parent = temp_dir("concurrent");
		let path = parent.join("app");

		let handles: Vec<_> = (0..16)
			.map(|_| {
				let app = app.clone();
				let path = path.clone();
				std::thread::spawn(move || prepare_default_path(&app, &path))
			})
			.collect();
		for handle in handles {
			handle.join().unwrap().unwrap();
		}

		assert_eq!(fs::read_to_string(path.join("public/index.php")).unwrap(), "<?php echo 'ok';");
		assert_eq!(fs::read_dir(&parent).unwrap().count(), 1, "temporary extraction directories must be removed");
		let _ = fs::remove_dir_all(&parent);
	}

	#[test]
	fn rejects_symlink() {
		let app = archive(&[("public/index.php", "<?php echo 'ok';")]);
		let parent = temp_dir("symlink");
		let target = parent.join("target");
		fs::create_dir(&target).unwrap();
		let link = parent.join("link");
		std::os::unix::fs::symlink(&target, &link).unwrap();

		assert!(prepare_default_path(&app, &link).is_err());
		let _ = fs::remove_dir_all(&parent);
	}

	#[test]
	fn creates_private_directory() {
		let app = archive(&[("public/index.php", "<?php echo 'ok';")]);
		let parent = temp_dir("private");
		let path = parent.join("app");
		prepare_default_path(&app, &path).unwrap();
		assert_eq!(fs::symlink_metadata(&path).unwrap().mode() & 0o777, 0o700);
		let _ = fs::remove_dir_all(&parent);
	}

	#[test]
	fn restricts_owned_directory() {
		let app = archive(&[("public/index.php", "<?php echo 'ok';")]);
		let parent = temp_dir("restrict");
		let path = parent.join("app");
		fs::create_dir(&path).unwrap();
		fs::set_permissions(&path, fs::Permissions::from_mode(0o777)).unwrap();
		prepare_default_path(&app, &path).unwrap();
		assert_eq!(fs::symlink_metadata(&path).unwrap().mode() & 0o777, 0o700);
		let _ = fs::remove_dir_all(&parent);
	}

	#[test]
	fn rejects_unsafe_parent() {
		let app = archive(&[("public/index.php", "<?php echo 'ok';")]);
		let parent = temp_dir("unsafe");
		fs::set_permissions(&parent, fs::Permissions::from_mode(0o777)).unwrap();
		let err = prepare_default_path(&app, &parent.join("app")).unwrap_err().to_string();
		assert!(err.contains("sticky bit"), "{err}");

		fs::set_permissions(&parent, fs::Permissions::from_mode(0o1777)).unwrap();
		prepare_default_path(&app, &parent.join("app")).unwrap();
		let _ = fs::remove_dir_all(&parent);
	}

	#[test]
	fn rejects_non_local_names() {
		let mut builder = tar::Builder::new(Vec::new());
		let mut header = tar::Header::new_gnu();
		header.set_mode(0o644);
		header.set_size(1);
		// The tar crate refuses ".." in append paths; write the raw name.
		header.as_gnu_mut().unwrap().name[..9].copy_from_slice(b"../escape");
		header.set_cksum();
		builder.append(&header, &b"x"[..]).unwrap();
		let app = builder.into_inner().unwrap();

		let parent = temp_dir("escape");
		let err = untar(&app, &parent.join("app")).unwrap_err().to_string();
		assert!(err.contains("invalid name"), "{err}");
		let _ = fs::remove_dir_all(&parent);
	}
}
