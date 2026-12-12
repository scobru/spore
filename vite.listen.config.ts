// The standalone radio listener (listen/, src/listen/): a static site, deployable anywhere.
// `npm run dev` serves it too, at /listen/.
import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";

export default defineConfig({
  root: "listen",
  base: "./",
  plugins: [react(), tailwindcss()],
  server: { port: 1620, strictPort: true },
  build: { outDir: "../dist-listen", emptyOutDir: true },
});
