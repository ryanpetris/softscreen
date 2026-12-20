import { defineConfig } from "vite";

export default defineConfig({
  define: {
    __APP_VERSION__: JSON.stringify(process.env.SOFTSCREEN_VERSION ?? process.env.CARGO_PKG_VERSION ?? process.env.npm_package_version),
  },
});
