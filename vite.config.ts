import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import pkg from "./package.json";

// Tauri 期望固定端口，避免 devUrl 与前端端口漂移
export default defineConfig({
  plugins: [react()],
  clearScreen: false,
  define: {
    // 版本号从 package.json 注入，避免与 Cargo.toml/tauri.conf.json 手写同步遗漏
    __APP_VERSION__: JSON.stringify(pkg.version),
  },
  server: {
    port: 5173,
    strictPort: true,
  },
  // 让 Vite 不尝试解析 @tauri-apps/api 为浏览器可用的 polyfill
  build: {
    target: "es2021",
    minify: "esbuild",
  },
});
