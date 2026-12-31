import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'

export default defineConfig({
  plugins: [react()],
  clearScreen: false,
  server: {
    port: 5173,
    host: '0.0.0.0',
    // ai: claude-sonnet-5-6 | 2026-12-30
    // For running without the shared Caddy: the API (RECIPE_STANDALONE=true, API_PORT=8001)
    // takes requests without the /api prefix. Behind Caddy, /api never reaches Vite.
    proxy: {
      '/api': { target: 'http://127.0.0.1:8001', rewrite: (path) => path.replace(/^\/api/, '') },
    },
  },
})
