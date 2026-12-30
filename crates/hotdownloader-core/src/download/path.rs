use std::path::Path;

use super::{config::DownloadConfig, filename};
use crate::download::context::SongInfo;

/// 只解析模板本身的分隔符，歌曲字段中的斜杠不会改变目录层级。
pub(crate) fn directory_parts(template: &str) -> Result<Vec<&str>, String> {
    let template = template.trim();
    let parts: Vec<_> = template
        .split(['/', '\\'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if template.len() > 512
        || template.starts_with(['/', '\\'])
        || template.contains(':')
        || parts.len() > 4
        || parts
            .iter()
            .any(|part| part.trim_end_matches([' ', '.']).is_empty())
    {
        return Err("请使用最多四级的相对子目录，不能包含盘符、冒号或 .、.. 目录".into());
    }
    Ok(parts)
}

/// 模板生成的路径不能借已有链接跳到下载根目录以外。
pub(super) fn check_subdirectories(root: &Path, target: &Path) -> Result<(), String> {
    let Ok(relative) = target.strip_prefix(root) else {
        // 已排队任务可能仍使用设置变更前锁定的下载目录。
        return Ok(());
    };
    let mut path = root.to_path_buf();
    for component in relative.components() {
        if !matches!(component, std::path::Component::Normal(_)) {
            return Err("无效的下载子目录".into());
        }
        path.push(component);
        match path.symlink_metadata() {
            Ok(metadata) => {
                #[cfg(windows)]
                let linked = {
                    use std::os::windows::fs::MetadataExt;
                    metadata.file_attributes() & 0x400 != 0
                };
                #[cfg(not(windows))]
                let linked = metadata.is_symlink();
                if linked || !metadata.is_dir() {
                    return Err(format!("下载子目录必须是普通目录：{}", path.display()));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(format!("无法访问下载子目录：{error}")),
        }
    }
    Ok(())
}

pub fn resolve_task_path(
    config: &DownloadConfig,
    info: &SongInfo,
    quality_filename: &str,
) -> Result<(bool, String, Option<String>), String> {
    let root = Path::new(&config.download_dir);
    let mut parent = root.to_path_buf();
    if config.download_dir != "saf://" {
        let parts = directory_parts(&config.directory_template)?;
        for (index, part) in parts.iter().enumerate() {
            let value = filename::apply_template(
                part,
                &info.artist,
                &info.title,
                &info.album,
                &info.quality,
            );
            let value = filename::sanitize_name(value.trim().trim_end_matches([' ', '.']));
            let name = if value.is_empty() { "未知" } else { &value };
            // 为后续目录和文件名留出空间，截断沿用文件名的摘要规则。
            let budget = if cfg!(windows) {
                filename_unit_budget(&parent, false)? / (parts.len() - index + 1)
            } else {
                filename::MAX_COMPONENT_LENGTH
            };
            let bounded = filename::bounded_filename(name, "", "", budget)?;
            parent.push(bounded.trim_end_matches('.'));
        }
        check_subdirectories(root, &parent)?;
    }
    resolve_download_path(
        &parent.to_string_lossy(),
        &config.naming_template,
        config.saf_folder_uri.as_deref(),
        info,
        quality_filename,
    )
}

/// 根据任务设置计算最终文件位置，返回 SAF 标志、路径或文件名、SAF 文件夹 URI。
/// SAF 只在 Android 构建中生效；普通服务端始终使用本地文件系统路径。
pub fn resolve_download_path(
    dir_setting: &str,
    template_setting: &str,
    saf_uri_setting: Option<&str>,
    song_info: &SongInfo,
    quality_filename: &str,
) -> Result<(bool, String, Option<String>), String> {
    let stem = filename::build_filename(template_setting, song_info);
    let raw_ext = Path::new(quality_filename)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("flac");
    let extension = map_decrypted_extension(raw_ext);

    if dir_setting == "saf://" && cfg!(target_os = "android") && saf_uri_setting.is_some() {
        // SAF 适配器需要相对文件名及文件夹 URI，不能提前拼成普通文件系统路径。
        Ok((
            true,
            bounded_path(Path::new(""), &stem, extension, "", true)?,
            saf_uri_setting.map(str::to_string),
        ))
    } else {
        Ok((
            false,
            bounded_path(Path::new(dir_setting), &stem, extension, "", false)?,
            None,
        ))
    }
}

/// Windows 全路径预算包含当前目录和分隔符；其他平台仍统一限制单个文件名。
pub fn filename_unit_budget(parent: &Path, is_saf: bool) -> Result<usize, String> {
    if is_saf || !cfg!(windows) {
        return Ok(filename::MAX_COMPONENT_LENGTH);
    }
    let absolute = if parent.is_absolute() {
        parent.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| format!("无法解析下载目录: {error}"))?
            .join(parent)
    };
    let text = absolute.to_string_lossy();
    let text = text
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .unwrap_or_else(|| text.strip_prefix(r"\\?\").unwrap_or(&text).to_string());
    let separator = usize::from(!text.ends_with(['\\', '/']));
    Ok(259usize
        .saturating_sub(text.encode_utf16().count() + separator)
        .min(filename::MAX_COMPONENT_LENGTH))
}

pub fn bounded_path(
    parent: &Path,
    stem: &str,
    extension: &str,
    suffix: &str,
    is_saf: bool,
) -> Result<String, String> {
    let name = filename::bounded_filename(
        stem,
        extension,
        suffix,
        filename_unit_budget(parent, is_saf)?,
    )?;
    Ok(if is_saf {
        name
    } else {
        parent.join(name).to_string_lossy().into_owned()
    })
}

pub fn numbered_path(original: &str, number: usize, is_saf: bool) -> Result<String, String> {
    let path = Path::new(original);
    bounded_path(
        path.parent().unwrap_or_else(|| Path::new(".")),
        path.file_stem()
            .and_then(|stem| stem.to_str())
            .ok_or("无效文件名")?,
        path.extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or(""),
        &format!(" ({number})"),
        is_saf,
    )
}

pub fn truncation_warning(path: &str) -> Option<String> {
    let stem = Path::new(path).file_stem()?.to_str()?;
    filename::truncated_digest(stem)?;
    Some(format!(
        "文件名过长已做截断处理：{}",
        Path::new(path).file_name()?.to_string_lossy()
    ))
}

/// 加密扩展名在落盘时对应实际可播放的音频格式。
pub fn map_decrypted_extension(extension: &str) -> &str {
    match extension {
        "mgg" => "ogg",
        "mflac" => "flac",
        _ => extension,
    }
}

#[cfg(test)]
mod tests {
    use super::{map_decrypted_extension, resolve_download_path};
    use crate::download::context::SongInfo;

    #[test]
    fn encrypted_extension_uses_playable_output_format() {
        assert_eq!(map_decrypted_extension("mgg"), "ogg");
        assert_eq!(map_decrypted_extension("mflac"), "flac");
    }

    #[test]
    fn path_uses_sanitized_template_and_decrypted_extension() {
        let info = SongInfo {
            title: "a/b".into(),
            artist: "Singer".into(),
            album: String::new(),
            quality: String::new(),
            cover_url: String::new(),
        };
        let (is_saf, path, uri) = resolve_download_path(
            "downloads",
            "{song} - {artist}",
            None,
            &info,
            "encrypted.mflac",
        )
        .unwrap();

        assert!(!is_saf);
        assert_eq!(
            path,
            std::path::Path::new("downloads")
                .join("a_b - Singer.flac")
                .to_string_lossy()
        );
        assert!(uri.is_none());
    }

    #[test]
    fn directory_template_is_relative_and_metadata_cannot_add_levels() {
        for invalid in [
            "../artist",
            "a/.. ",
            "./x",
            "/absolute",
            r"C:\path",
            r"\\share",
            "1/2/3/4/5",
        ] {
            assert!(super::directory_parts(invalid).is_err(), "{invalid}");
        }
        let root = std::env::temp_dir().join("hotdownloader-template");
        let mut config = super::DownloadConfig::from_settings(
            &serde_json::json!({"directoryTemplate":"{artist}/{album}/{quality}", "namingTemplate":"{song}"}),
            &root.to_string_lossy(),
        );
        let info = SongInfo {
            title: "Test".into(),
            artist: "../组\\合".into(),
            album: "CON. ".into(),
            quality: "flac".into(),
            cover_url: String::new(),
        };
        let resolve = |config: &super::DownloadConfig| {
            super::resolve_task_path(config, &info, "test.flac")
                .unwrap()
                .1
        };
        assert_eq!(
            std::path::Path::new(&resolve(&config)),
            root.join(".._组_合")
                .join("_CON")
                .join("flac")
                .join("Test.flac")
        );
        config.directory_template.clear();
        assert_eq!(
            std::path::Path::new(&resolve(&config)),
            root.join("Test.flac")
        );
        config.directory_template = "{album}".into();
        for album in ["..".to_string(), String::new(), "🎵".repeat(200)] {
            let info = SongInfo {
                album,
                ..info.clone()
            };
            let path = super::resolve_task_path(&config, &info, "test.flac")
                .unwrap()
                .1;
            let parent = std::path::Path::new(&path).parent().unwrap();
            assert_eq!(parent.parent(), Some(root.as_path()));
            let folder = parent.file_name().unwrap().to_str().unwrap();
            assert!(folder.len() <= 255 && !folder.ends_with('.'));
            assert!(folder == "未知" || folder.contains('~'));
        }
    }

    #[test]
    fn long_directory_budget_covers_numbering_and_sidecars() {
        let parent = std::env::temp_dir()
            .join("d".repeat(65))
            .join("e".repeat(65));
        let path = super::bounded_path(&parent, &"长歌名🎵".repeat(100), "mp3", "", false).unwrap();
        let numbered = super::numbered_path(&path, 9999, false).unwrap();
        for path in [&path, &numbered] {
            let name = std::path::Path::new(path)
                .file_name()
                .unwrap()
                .to_str()
                .unwrap();
            assert!(
                name.encode_utf16().count() <= super::filename_unit_budget(&parent, false).unwrap()
            );
            assert!(name.len() <= 255);
            assert!(super::truncation_warning(path).is_some());
            assert!(
                std::path::Path::new(path)
                    .with_extension("jpeg")
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .len()
                    <= 255
            );
        }
        assert_ne!(path, numbered);
    }

    #[cfg(windows)]
    #[test]
    fn an_unfixable_directory_is_reported_before_file_creation() {
        assert!(super::bounded_path(
            std::path::Path::new(&format!("C:\\{}", "d".repeat(255))),
            "song",
            "flac",
            "",
            false
        )
        .unwrap_err()
        .contains("缩短下载目录"));
    }
}
