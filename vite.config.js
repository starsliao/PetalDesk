// @ts-nocheck
import { defineConfig } from "vite";
import { sveltekit } from "@sveltejs/kit/vite";
import react from "@vitejs/plugin-react";

// @ts-expect-error process is a nodejs global
const host = process.env.TAURI_DEV_HOST;

/**
 * SvelteKit 的页面不经过 Vite 的 transformIndexHtml，@vitejs/plugin-react 的
 * Fast Refresh preamble 不会被注入，React 模块会报 “can't detect preamble”。
 * 用一个虚拟模块在 React 之前执行 preamble；生产构建不需要，返回空模块。
 */
function reactPreamblePlugin() {
  let dev = false;
  let base = "/";
  const virtualId = "virtual:react-preamble";
  const resolvedId = "\0" + virtualId;
  return {
    name: "petaldesk-react-preamble",
    configResolved(config) {
      dev = config.command === "serve";
      base = config.base;
    },
    resolveId(id) {
      if (id === virtualId) return resolvedId;
      return null;
    },
    load(id) {
      if (id !== resolvedId) return null;
      return dev ? react.preambleCode.replace(/__BASE__/g, base) : "export {};";
    },
  };
}

// https://vite.dev/config/
export default defineConfig(async () => ({
  plugins: [sveltekit(), react(), reactPreamblePlugin()],

  // Vite options tailored for Tauri development and only applied in `tauri dev` or `tauri build`
  //
  // 1. prevent Vite from obscuring rust errors
  clearScreen: false,
  // 2. tauri expects a fixed port, fail if that port is not available
  server: {
    port: 1420,
    strictPort: true,
    host: host || false,
    hmr: host
      ? {
          protocol: "ws",
          host,
          port: 1421,
        }
      : undefined,
    watch: {
      // 3. tell Vite to ignore watching `src-tauri`
      ignored: ["**/src-tauri/**"],
    },
  },
}));


