//! 随包预置插件：首次启动把内置的 LRCLib 歌词插件铺到插件目录。
//!
//! 本地曲目没有 `.lrc`、没有内嵌歌词时，取词全靠这个插件；不预置的话，用户得
//! 自己找包、解压、放对目录才能用上，等于「装了播放器还是没歌词」。这里只在
//! 插件目录不存在时写一次——用户自己升级或改过的插件一律不动。

const PLUGIN_ID: &str = "lrclib-lyrics";

/// 预置歌词插件（仅 Windows：内置的 helper 只有 windows exe）。
pub fn ensure_bundled() {
    if !cfg!(target_os = "windows") {
        return;
    }
    let dir = crate::plugins_dir().join(PLUGIN_ID);
    if dir.join("plugin.json").is_file() {
        return;
    }
    let files: [(&str, &[u8]); 4] = [
        (
            "plugin.json",
            include_bytes!("../assets/lrclib-lyrics/plugin.json"),
        ),
        ("index.js", include_bytes!("../assets/lrclib-lyrics/index.js")),
        (
            "locales/zh-CN.json",
            include_bytes!("../assets/lrclib-lyrics/locales/zh-CN.json"),
        ),
        (
            "bin/read-index-windows-amd64.exe",
            include_bytes!("../assets/lrclib-lyrics/bin/read-index-windows-amd64.exe"),
        ),
    ];
    for (rel, bytes) in files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            if let Err(err) = std::fs::create_dir_all(parent) {
                log::warn!("预置歌词插件建目录失败 {}: {err}", parent.display());
                return;
            }
        }
        if let Err(err) = std::fs::write(&path, bytes) {
            log::warn!("预置歌词插件写入失败 {}: {err}", path.display());
            return;
        }
    }
    log::info!("已预置歌词插件 {}", dir.display());
}

#[cfg(test)]
mod tests {
    // 断言内置资产没被换坏：manifest 能解析、id 对得上、helper 不是空文件
    #[test]
    fn bundled_lrclib_assets_are_valid() {
        let manifest: serde_json::Value =
            serde_json::from_slice(include_bytes!("../assets/lrclib-lyrics/plugin.json"))
                .expect("plugin.json 解析失败");
        assert_eq!(manifest["id"].as_str(), Some("lrclib-lyrics"));
        assert_eq!(manifest["main"].as_str(), Some("index.js"));
        let js = include_bytes!("../assets/lrclib-lyrics/index.js");
        assert!(js.len() > 10_000, "index.js 太小，可能放错文件");
        let exe = include_bytes!("../assets/lrclib-lyrics/bin/read-index-windows-amd64.exe");
        assert_eq!(&exe[..2], b"MZ", "helper 不是 Windows 可执行文件");
    }
}
