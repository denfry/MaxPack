use std::path::{Path, PathBuf};

use crate::{Error, IoResultExt, Result};

pub fn validate_archive_path(value: &str) -> Result<PathBuf> {
    if value.is_empty() {
        return Err(unsafe_path(value, "path is empty"));
    }
    if value.starts_with('/') || value.starts_with('\\') {
        return Err(unsafe_path(value, "absolute paths are forbidden"));
    }
    if value.contains('\0') {
        return Err(unsafe_path(value, "NUL is forbidden"));
    }

    let mut output = PathBuf::new();
    for (index, component) in value.split('/').enumerate() {
        if component.is_empty() {
            return Err(unsafe_path(value, "empty path component"));
        }
        if component == "." || component == ".." {
            return Err(unsafe_path(value, "dot components are forbidden"));
        }
        if component.contains('\\') {
            return Err(unsafe_path(
                value,
                "backslash is forbidden in archive paths",
            ));
        }
        if index == 0 && component.len() >= 2 && component.as_bytes()[1] == b':' {
            return Err(unsafe_path(value, "drive-prefixed paths are forbidden"));
        }
        #[cfg(windows)]
        validate_windows_component(value, component)?;
        output.push(component);
    }
    Ok(output)
}

#[cfg(windows)]
fn validate_windows_component(full_path: &str, component: &str) -> Result<()> {
    if component.contains(':') {
        return Err(unsafe_path(full_path, "colon is forbidden on Windows"));
    }
    if component.ends_with('.') || component.ends_with(' ') {
        return Err(unsafe_path(
            full_path,
            "trailing dots and spaces are unsafe on Windows",
        ));
    }
    let stem = component
        .split('.')
        .next()
        .unwrap_or(component)
        .trim_end_matches([' ', '.'])
        .to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if reserved {
        return Err(unsafe_path(full_path, "reserved Windows device name"));
    }
    Ok(())
}

fn unsafe_path(path: &str, reason: &'static str) -> Error {
    Error::UnsafePath {
        path: path.to_owned(),
        reason,
    }
}

pub(crate) fn prepare_destination_root(destination: &Path) -> Result<PathBuf> {
    if destination.exists() {
        let metadata = std::fs::symlink_metadata(destination).at(destination)?;
        if metadata.file_type().is_symlink() {
            return Err(Error::UnsafePath {
                path: destination.display().to_string(),
                reason: "destination root may not be a symlink",
            });
        }
        if !metadata.is_dir() {
            return Err(Error::InvalidInput(format!(
                "destination is not a directory: {}",
                destination.display()
            )));
        }
    } else {
        std::fs::create_dir_all(destination).at(destination)?;
    }
    std::fs::canonicalize(destination).at(destination)
}

pub(crate) fn ensure_safe_parent(root: &Path, relative: &Path) -> Result<PathBuf> {
    let parent = relative.parent().unwrap_or_else(|| Path::new(""));
    let mut current = root.to_path_buf();
    for component in parent.components() {
        current.push(component.as_os_str());
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(Error::UnsafePath {
                        path: relative.display().to_string(),
                        reason: "parent traverses a symlink",
                    });
                }
                if !metadata.is_dir() {
                    return Err(Error::UnsafePath {
                        path: relative.display().to_string(),
                        reason: "parent component is not a directory",
                    });
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&current).at(&current)?;
            }
            Err(source) => {
                return Err(Error::Io {
                    path: current,
                    source,
                });
            }
        }
    }
    Ok(root.join(relative))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal_and_absolute_paths() {
        for value in ["../x", "a/../../x", "/root", "\\\\server\\share", "C:/x"] {
            assert!(validate_archive_path(value).is_err(), "{value}");
        }
    }

    #[test]
    fn accepts_unicode_relative_path() {
        assert_eq!(
            validate_archive_path("данные/😀.txt").unwrap(),
            PathBuf::from("данные").join("😀.txt")
        );
    }
}
