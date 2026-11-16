import { defineConfig } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';

export default defineConfig({
  plugins: [svelte()],
  build: {
    outDir: `${process.env.OUT ?? 'dist'}/client`,
    manifest: true,
    rollupOptions: { input: 'src/entry-client.js' },
  },
});
