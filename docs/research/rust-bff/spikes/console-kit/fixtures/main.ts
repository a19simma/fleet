import '../src/lib/console.css';
import { mount, type Component } from 'svelte';

const pages = import.meta.glob<{ default: Component }>('./pages/*.svelte');

/** Mounts the fixture page named by `data-fixture` on `<body>` into `#root`. */
async function start(): Promise<void> {
	const name = document.body.dataset['fixture'] ?? '';
	const load = pages[`./pages/${name}.svelte`];
	const target = document.getElementById('root');
	if (load === undefined || target === null) throw new Error('unknown fixture');
	mount((await load()).default, { target });
	target.dataset['mounted'] = 'true';
}

void start();
