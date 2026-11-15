import '../src/lib/console.css';
import { hydrate, mount, type Component } from 'svelte';

const pages = import.meta.glob<{ default: Component }>('./pages/*.svelte');

/** Mounts the fixture page named by `data-fixture` on `<body>` into `#root`, hydrating it when the build server-rendered it. */
async function start(): Promise<void> {
	const name = document.body.dataset['fixture'] ?? '';
	const load = pages[`./pages/${name}.svelte`];
	const target = document.getElementById('root');
	if (load === undefined || target === null) throw new Error('unknown fixture');
	const page = (await load()).default;
	if (target.hasChildNodes()) hydrate(page, { target });
	else mount(page, { target });
	target.dataset['mounted'] = 'true';
}

void start();
