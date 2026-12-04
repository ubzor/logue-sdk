// GET /api/seeds — the local seed store (prisma/dev.db), list view.
// One row per saved 16-wave wavetable seed (see prisma/schema.prisma and
// scripts/make_seed.mjs). Read-only; the pipeline upserts rows directly.
import { PrismaClient } from '@prisma/client';
import { json } from '@sveltejs/kit';
import type { RequestHandler } from '@sveltejs/kit';

const prisma = new PrismaClient();

export const GET: RequestHandler = async () => {
	// Alphabetical by name (the leading "NN " table prefix makes this the
	// table order too) — NOT createdAt: insertion order reads as "random".
	const rows = await prisma.waveTableSeed.findMany({ orderBy: { name: 'asc' }, include: { pack: true } });
	return json(
		rows.map((r) => ({
			id: r.id,
			name: r.name,
			sourceDir: r.sourceDir,
			packName: r.pack.name,
			packPath: r.pack.path,
			method: r.method,
			selectedIndices: JSON.parse(r.selectedIndices),
			packetBytes: r.packetBytes,
			metrics: JSON.parse(r.metrics),
			createdAt: r.createdAt.toISOString(),
		}))
	);
};
