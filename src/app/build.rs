use std::fs;

/// 逐文件监听 ui/dist：Tauri 在编译期嵌入前端资产，但只监听目录对「同名文件覆盖」
/// 不敏感（Vite 每次重建 assets 的 mtime 变化在部分文件系统上也检测不到）——
/// 逐文件声明才能在每次前端构建后可靠触发重编，避免二进制里引用新 hash 却缺资产（白屏）。
fn declare_frontend_inputs() {
    let dist = std::path::Path::new("ui/dist");
    println!("cargo:rerun-if-changed=ui/dist");
    println!("cargo:rerun-if-changed=ui/dist/index.html");
    if let Ok(entries) = fs::read_dir(dist) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                println!("cargo:rerun-if-changed={}", path.display());
                if let Ok(sub) = fs::read_dir(&path) {
                    for f in sub.flatten() {
                        println!("cargo:rerun-if-changed={}", f.path().display());
                    }
                }
            } else {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }
}

fn main() {
    declare_frontend_inputs();
    tauri_build::build()
}
