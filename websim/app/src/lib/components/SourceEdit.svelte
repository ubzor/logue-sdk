<!-- SourceEdit — panel for editing the SOURCES of the active wave.
      Stage 2: the wave carries 1..8 LIVE voices (packed model — no
      disabled slots). The cards are laid out in a wrapping grid (the last
      cell is the CombineEdit column). Each card has:
        - a "−" button (removes the voice; disabled for the last one)
        - type selector (30 source shapes)
        - 4 sliders: Harmonic / Phase / Gain / Bias
        - a per-source warp stack
      Plus an "+ Add" button (appends a voice; disabled at 8).
      The whole panel is disabled (pointer-events none, dimmed) when
      no wave is active (active === null). -->
<script>
	import { editor } from '$lib/editor/store.svelte';
	import { SOURCE_TYPES, SOURCE_PARAM_SPECS, TEETH_SIG_GRID } from '$lib/editor/types';
	import WarpStack from '$lib/components/WarpStack.svelte';
	import CombineEdit from '$lib/components/CombineEdit.svelte';

	// Reactive prop from the parent (+page.svelte).
	// store — which store to read/mutate: the GLOBAL editor by default
	// (Wavetable tab — engine-bound, bit-for-bit as before), or a
	// LocalRecipeStore (the Import Wave tab's fitted recipe — tab-local
	// preview state, NEVER sent to the engine wavetable). `editor` stays
	// imported solely as the default value.
	let { active = $bindable(null), store = editor } = $props();

	// Slider formatting. Harmonic uses a 0.25 step (subharmonics f/4, f/2
	// plus upper harmonics), so it needs up to 2 fractional digits to show
	// the real value (the old Math.round hid the 0.25/0.5/0.75 steps and
	// made the slider look like it moved in integer steps).
	function fmtVal(key, v) {
		return Number(v).toFixed(2);
	}

	// Add: append a new voice (the store no-ops at the 8-voice cap).
	function addSource() {
		if (active === null) return;
		store.addSource(active);
	}

	// Remove: splice the voice out (the store keeps ≥1).
	function removeSource(srcIndex) {
		if (active === null) return;
		store.removeSource(active, srcIndex);
	}
</script>

<div class="flex flex-col gap-3 source-edit" class:source-edit--disabled={active === null}>
	<!-- Header -->
	<div class="flex items-center justify-between">
		<div class="text-xs uppercase tracking-wide opacity-60">
			Sources {#if active !== null}— Wave <span class="font-mono">{active + 1}</span>
			· <span class="font-mono">{store.waves[active]?.sources.length}/8</span>{/if}
		</div>
		<button type="button"
			class="btn btn-soft btn-xs"
			disabled={active === null || (store.waves[active]?.sources.length ?? 0) >= 8}
			onclick={addSource}
			title="Add a voice (up to 8)">
			+ Add
		</button>
	</div>

	<!-- Voice cards (wrapping grid, one active wave).
	     {#key active} forces the WHOLE panel (source cards + their warp
	     stacks + the CombineEdit column) to be torn down and rebuilt whenever
	     the active wave changes. This guarantees every child re-reads
	     store.waves[active] from scratch, so no per-wave state (warp stacks,
	     combine type, modifiers) leaks from one frame to another. -->
	{#if active !== null}
		{#key active}
		<div class="src-row">
			{#each store.waves[active].sources as src, sIdx (sIdx)}
				<div class="src-card flex flex-col gap-1.5 src-slot--on">

					<!-- Source header row -->
					<div class="flex items-center gap-1.5">
						<span class="text-xs font-semibold flex-1">
							Voice {sIdx + 1}
						</span>
						<button type="button"
							class="btn btn-ghost btn-xs src-remove"
							disabled={store.waves[active].sources.length <= 1}
							onclick={() => removeSource(sIdx)}
							title="Remove this voice">
							−
						</button>
					</div>

					<!-- Type selector + sliders -->
					<select class="select select-primary select-xs w-full"
						value={src.type}
						onchange={(e) => store.setSourceType(active, sIdx, e.currentTarget.value)}
						title="Source type">
						{#each SOURCE_TYPES as st (st)}
							<option value={st}>{st}</option>
						{/each}
					</select>

					<!-- Harmonic/Phase are render-inert for a Teeth source
					     (its row is the peak bank) — hide them there. -->
					{#each SOURCE_PARAM_SPECS.filter((sp) => src.type !== 'Teeth' || sp.key === 'gain' || sp.key === 'bias') as spec (spec.key)}
						<div class="src-param">
							<span class="src-param__lbl">{spec.label ?? spec.key}</span>
							<input type="range"
								min={spec.min} max={spec.max} step={spec.step}
								class="range range-primary range-xs flex-1 min-w-0"
								bind:value={src[spec.key]}
								oninput={() => store.setSourceParam(active, sIdx, spec.key, src[spec.key])} />
							<span class="badge badge-soft badge-primary badge-xs font-mono shrink-0 text-right src-param__val">
								{fmtVal(spec.key, src[spec.key])}
							</span>
						</div>
					{/each}

					<!-- Wire v4 (REPORT §25): the Teeth peak bank — 8 slots
					     × (position phase, width σ on the device grid,
					     amplitude; amp 0 = peak OFF, dimmed row). -->
					{#if src.type === 'Teeth'}
						<div class="src-teeth">
							<span class="text-[11px] uppercase tracking-wide opacity-60">Peaks</span>
							{#each src.teeth ?? [] as pk, pIdx (pIdx)}
								<div class="teeth-row" class:teeth-row--off={pk.amp === 0}>
									<span class="teeth-row__lbl" title="Peak number">
										{pIdx + 1}
									</span>
									<input type="range"
										min={0} max={1} step={1 / 255}
										class="range range-primary range-xs flex-1 min-w-0"
										bind:value={pk.pos}
										title="Position (phase 0..1, q8 on the wire)"
										oninput={() => store.setTeethPeak(active, sIdx, pIdx, 'pos', pk.pos)} />
									<select class="select select-primary select-xs teeth-row__sel"
										value={pk.width}
										title="Width σ (device grid)"
										onchange={(e) => store.setTeethPeak(active, sIdx, pIdx, 'width', e.currentTarget.valueAsNumber)}>
										{#each TEETH_SIG_GRID as g (g)}
											<option value={g}>{g}</option>
										{/each}
									</select>
									<input type="range"
										min={-1} max={1} step={1 / 1000}
										class="range range-primary range-xs flex-1 min-w-0"
										bind:value={pk.amp}
										title="Amplitude (−1..1, q12 on the wire; 0 = OFF)"
										oninput={() => store.setTeethPeak(active, sIdx, pIdx, 'amp', pk.amp)} />
									<span class="badge badge-soft badge-xs font-mono shrink-0 teeth-row__val">
										{pk.amp === 0 ? 'off' : pk.amp.toFixed(3)}
									</span>
								</div>
							{/each}
						</div>
					{/if}

					<!-- Per-source warp stack -->
					<div class="src-warps">
						<span class="text-[11px] uppercase tracking-wide opacity-60">Warps</span>
						<WarpStack waveIndex={active} target="source" srcIndex={sIdx} store={store} />
					</div>
				</div>
			{/each}

		<!-- Last column: combine settings for the active wave -->
		<CombineEdit waveIndex={active} store={store} />
		</div>
		{/key}
	{/if}
</div>

<style>
	/* Voice cards + the CombineEdit column wrap: up to 8 cards, five per row
	   on wide screens, fewer as the panel narrows. */
	.src-row {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(10.5rem, 1fr));
		gap: 0.5rem;
		align-items: start;
	}

	.src-card {
		padding: 0.5rem;
		border-radius: 0.375rem;
		border: 1px solid color-mix(in srgb, var(--color-border, #555) 40%, transparent);
		min-width: 0;
	}
	.src-slot--on {
		border-color: color-mix(in srgb, var(--color-primary, #8b5cf6) 45%, transparent);
	}

	/* Compact param row: short label, slider, tiny value badge. */
	.src-param {
		display: flex;
		align-items: center;
		gap: 0.375rem;
	}
	.src-param__lbl {
		width: 2.25rem;
		flex-shrink: 0;
		font-size: 10px;
		opacity: 0.7;
		text-overflow: ellipsis;
		white-space: nowrap;
		overflow: hidden;
	}
	.src-param__val {
		min-width: 2.5rem;
		font-size: 10px;
		padding: 0 0.25rem;
	}
	.src-remove {
		line-height: 1;
		padding: 0 0.4rem;
	}
	.src-warps {
		display: flex;
		flex-direction: column;
		gap: 0.375rem;
		margin-top: 0.25rem;
		border-top: 1px dashed color-mix(in srgb, var(--color-border, #555) 40%, transparent);
		padding-top: 0.375rem;
	}

	/* Wire v4 Teeth peak bank: 8 rows × (pos slider · σ select · amp
	   slider · value badge). OFF peaks (amp = 0) are dimmed. */
	.src-teeth {
		display: flex;
		flex-direction: column;
		gap: 0.25rem;
		margin-top: 0.25rem;
		border-top: 1px dashed color-mix(in srgb, var(--color-border, #555) 40%, transparent);
		padding-top: 0.375rem;
	}
	.teeth-row {
		display: flex;
		align-items: center;
		gap: 0.25rem;
	}
	.teeth-row--off {
		opacity: 0.45;
	}
	.teeth-row__lbl {
		width: 0.75rem;
		flex-shrink: 0;
		font-size: 10px;
		font-family: monospace;
		opacity: 0.7;
		text-align: center;
	}
	.teeth-row__sel {
		width: 3.1rem;
		flex-shrink: 0;
	}
	.teeth-row__val {
		min-width: 3rem;
		font-size: 10px;
		padding: 0 0.25rem;
		text-align: right;
	}

	.source-edit--disabled {
		pointer-events: none;
		opacity: 0.45;
	}
</style>
