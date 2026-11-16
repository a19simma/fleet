import { vitePreprocess } from '@sveltejs/vite-plugin-svelte';

/**
 * Svelte config for the console kit. `Table` makes its scroll region focusable
 * on purpose (WCAG 2.1.1 for keyboard scrolling), as `ui/` does.
 */
export default {
	preprocess: vitePreprocess(),
	compilerOptions: {
		warningFilter: (/** @type {{ code: string }} */ warning) => warning.code !== 'a11y_no_noninteractive_tabindex'
	}
};
