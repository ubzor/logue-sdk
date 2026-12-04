// GET /api/seeds/[id] — one seed: the 16 WaveConfigs (slot order) for
// one-click loading into the Wavetable component, plus the device wire-v4
// packet (base64) and per-wave fit metrics.
import { PrismaClient } from '@prisma/client';
import { json } from '@sveltejs/kit';
import type { RequestHandler } from '@sveltejs/kit';

const prisma = new PrismaClient();

export const GET: RequestHandler = async ({ params }) => {
	const rec = await prisma.waveTableSeed.findUnique({ where: { id: Number(params.id) } });
	if (!rec) return json({ error: 'seed not found' }, { status: 404 });
	return json({
		id: rec.id,
		name: rec.name,
		sourceDir: rec.sourceDir,
		method: rec.method,
		selectedIndices: JSON.parse(rec.selectedIndices),
		waves: JSON.parse(rec.waves),
		packetB64: Buffer.from(rec.packet).toString('base64'),
		packetBytes: rec.packetBytes,
		metrics: JSON.parse(rec.metrics),
		createdAt: rec.createdAt.toISOString(),
		updatedAt: rec.updatedAt.toISOString(),
	});
};
