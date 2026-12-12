import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

// Tauri 前端：固定端口与 devUrl 对齐；构建产物给 tauri.conf.json 的 frontendDist
export default defineConfig({
  // Tauri 生产环境用自定义协议加载前端：资源必须用相对路径
  // （绝对 /assets/... 在 tauri:// 与 file:// 下都可能解析失败导致白屏）
  base: "./",
  plugins: [react()],
  clearScreen: false,
  server: {
    port: 5173,
    strictPort: true,
  },
  build: {
    outDir: "dist",
    target: "es2021",
  },
});
