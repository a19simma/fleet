import { defineConfig } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';

const leak = process.env.SSR_ENTRY === 'leak';

export default defineConfig({
  plugins: [svelte()],
  ssr: { noExternal: true, target: 'webworker' },
  build: {
    ssr: leak ? 'src/entry-leak.js' : 'src/entry-server.js',
    outDir: `${process.env.OUT ?? 'dist'}/${leak ? 'ssr-leak' : 'ssr'}`,
    emptyOutDir: true,
    minify: false,
    rollupOptions: {
      output: { format: 'iife', name: 'SSR', entryFileNames: 'ssr.js', exports: 'named' },
    },
  },
});
