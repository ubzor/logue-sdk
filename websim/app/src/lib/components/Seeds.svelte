<!-- Seeds — the local 16-wave wavetable seed store (prisma/dev.db,
     populated by scripts/make_seed.mjs). Selecting a seed in the dropdown
     loads it into the Wavetable editor immediately (editor.setWaves).
     Read-only from the UI side. -->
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
		packName: string;
		packPath: string;
		method: string;
		selectedIndices: number[];
		packetBytes: number;
		metrics: SeedMetric[];
		createdAt: string;
	};

	let seeds = $state<Seed[]>([]);
	// Fetch error (distinct from "genuinely empty"): a failed fetch must NOT
	// render as "local store is empty" — that hides transient failures (the
	// fit batch writing the DB, a server-restart window) as an empty store.
	let fetchErr = $state('');
	// Pack filter: 'all' or a pack name. A pack = the source-folder collection
	// the table numbers are relative to (e.g. "wavetables 15"); new packs
	// appear automatically as their first table lands.
	let packSel = $state('all');
	let selId = $state<number | null>(null);
	let busy = $state(false);
	let msg = $state(''); // "loaded: …" or an error
	let loaded = $state<Seed | null>(null);

	const packs = $derived.by(() => {
		const m = new Map<string, { name: string; count: number; bytes: number }>();
		for (const s of seeds) {
			const e = m.get(s.packName) ?? { name: s.packName, count: 0, bytes: 0 };
			e.count++;
			e.bytes += s.packetBytes;
			m.set(s.packName, e);
		}
		return [...m.values()].sort((a, b) => a.name.localeCompare(b.name));
	});
	const filtered = $derived(packSel === 'all' ? seeds : seeds.filter((s) => s.packName === packSel));

	// Switching packs re-selects the first table of the pack (no load — the
	// load still happens only on an explicit table change).
	function onPackChange(): void {
		loaded = null;
		msg = '';
		selId = filtered.length > 0 ? filtered[0].id : null;
	}

	async function refresh(attempt = 0): Promise<void> {
		try {
			const r = await fetch('/api/seeds');
			if (!r.ok) throw new Error(`HTTP ${r.status}`);
			seeds = await r.json();
			fetchErr = '';
			if (selId == null && seeds.length > 0) selId = seeds[seeds.length - 1].id;
		} catch (e) {
			fetchErr = String((e as Error).message ?? e);
			// Transient (DB lock during a batch write, restart window):
			// auto-retry 4× with 2 s backoff before giving up.
			if (attempt < 4) {
				await new Promise((rs) => setTimeout(rs, 2000));
				await refresh(attempt + 1);
			}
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
	{#if seeds.length === 0 && fetchErr}
		<span class="opacity-60" title={fetchErr}>
			— failed to load the local store ({fetchErr}) — retrying…
		</span>
	{:else if seeds.length === 0}
		<span class="opacity-60">— local store is empty (scripts/make_seed.mjs)</span>
	{:else}
		{#if packs.length > 0}
			<select
				class="select select-xs"
				bind:value={packSel}
				onchange={onPackChange}
				title="Pack = the source-folder collection the table numbers are relative to. Filters the table list (no load — selecting a table does)."
			>
				<option value="all">pack: все ({seeds.length})</option>
				{#each packs as p (p.name)}
					<option value={p.name}>pack: {p.name} ({p.count} · {p.bytes} B)</option>
				{/each}
			</select>
		{/if}
		<select
			class="select select-xs"
			bind:value={selId}
			onchange={() => void load()}
			title="Saved 16-wave seeds (64-frame tables reduced by FPS, fitted to WaveConfig, packed into the device wire-v5 document). Selecting one loads it into the table immediately."
			style="max-width: 320px"
		>
			{#each filtered as s (s.id)}
				<option value={s.id} title={s.packName}>{s.name} · {s.packetBytes} B · rel {meanRel(s).toFixed(1)}%</option>
			{/each}
		</select>
		{#if sel()}
			<span
				class="badge badge-soft badge-sm font-mono"
				title={"Wire-v5 16-wave document (the «сид» for the device). Source frames: " +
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
