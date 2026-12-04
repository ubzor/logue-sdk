<!-- Seeds — the local 16-wave wavetable seed store (prisma/dev.db,
     populated by scripts/make_seed.mjs). One click loads a saved seed into
     the Wavetable editor (editor.setWaves). Read-only from the UI side. -->
<script lang="ts">
	import { onMount } from 'svelte';
	import { editor } from '$lib/editor/store.svelte';

	type SeedMetric = {
		idx: number;
		name: string;
		rmsErr: number;
		rel: number;
		maxErr: number;
		corr: number;
		k: number;
		ms: number;
	};
	type Seed = {
		id: number;
		name: string;
		sourceDir: string;
		method: string;
		selectedIndices: number[];
		packetBytes: number;
		metrics: SeedMetric[];
		createdAt: string;
	};

	let seeds = $state<Seed[]>([]);
	let selId = $state<number | null>(null);
	let busy = $state(false);
	let msg = $state(''); // "loaded: …" or an error
	let loaded = $state<Seed | null>(null);

	async function refresh(): Promise<void> {
		try {
			const r = await fetch('/api/seeds');
			if (r.ok) {
				seeds = await r.json();
				if (selId == null && seeds.length > 0) selId = seeds[seeds.length - 1].id;
			}
		} catch (e) {
			msg = String((e as Error).message ?? e);
		}
	}

	function sel(): Seed | null {
		return seeds.find((s) => s.id === selId) ?? null;
	}
	const meanRel = (s: Seed): number =>
		s.metrics.reduce((a, m) => a + m.rel, 0) / Math.max(1, s.metrics.length);

	async function load(): Promise<void> {
		const s = sel();
		if (!s || busy) return;
		busy = true;
		msg = '';
		try {
			const r = await fetch(`/api/seeds/${s.id}`);
			if (!r.ok) throw new Error(`seed ${s.id}: HTTP ${r.status}`);
			const d = await r.json();
			if (!Array.isArray(d.waves) || d.waves.length !== 16) throw new Error('seed record is corrupt (≠16 waves)');
			editor.setWaves(d.waves);
			loaded = s;
			msg = `loaded: ${s.name}`;
		} catch (e) {
			msg = String((e as Error).message ?? e);
		} finally {
			busy = false;
		}
	}

	onMount(() => {
		void refresh();
	});
</script>

<div class="flex items-center gap-2 flex-wrap text-xs">
	<span class="text-sm font-semibold tracking-wide">Seeds</span>
	{#if seeds.length === 0}
		<span class="opacity-60">— local store is empty (scripts/make_seed.mjs)</span>
	{:else}
		<select
			class="select select-xs"
			bind:value={selId}
			title="Saved 16-wave seeds (64-frame tables reduced by FPS, fitted to WaveConfig, packed into the device wire-v4 document)"
			style="max-width: 320px"
		>
			{#each seeds as s (s.id)}
				<option value={s.id}>{s.name} · {s.packetBytes} B · rel {meanRel(s).toFixed(1)}%</option>
			{/each}
		</select>
		<button type="button" class="btn btn-primary btn-xs" disabled={selId == null || busy} onclick={() => void load()}>
			{busy ? '…' : 'Load into table'}
		</button>
		{#if sel()}
			<span
				class="badge badge-soft badge-sm font-mono"
				title={"Wire-v4 16-wave document (the «сид» for the device). Source frames: " +
					sel().selectedIndices.map((i) => String(i).padStart(2, '0')).join(', ') +
					"\nPer-wave rel %: " + sel().metrics.map((m) => `${m.idx}:${m.rel.toFixed(1)}`).join(' ')}
			>
				сид {sel().packetBytes} B
			</span>
		{/if}
		{#if loaded}
			<span class="badge badge-soft badge-primary badge-sm">✓ {msg}</span>
		{:else if msg}
			<span class="badge badge-soft badge-error badge-sm">{msg}</span>
		{/if}
	{/if}
</div>
