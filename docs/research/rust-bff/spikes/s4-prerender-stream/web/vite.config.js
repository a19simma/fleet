import adapter from '@sveltejs/adapter-static';
import { sveltekit } from '@sveltejs/kit/vite';
import tailwindcss from '@tailwindcss/vite';
import { defineConfig } from 'vite';

const out = process.env.S4_BUILD_OUT || 'build';

export default defineConfig({
  plugins: [
    tailwindcss(),
    sveltekit({
      adapter: adapter({ pages: out, assets: out, fallback: '200.html' }),
      prerender: { crawl: false },
      csp: { mode: 'hash', directives: { 'script-src': ['self'], 'default-src': ['self'], 'connect-src': ['self'], 'object-src': ['none'], 'base-uri': ['none'], 'form-action': ['self'], 'img-src': ['self'], 'style-src-attr': ['unsafe-hashes', 'sha256-S8qMpvofolR8Mpjy4kQvEm7m1q8clzU4dfDH0AmvZjo='] } }
    })
  ]
});
