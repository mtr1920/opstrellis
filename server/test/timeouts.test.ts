// Upstream time budgets and client disconnects, against a local fake provider that can stall.
import { serve, type ServerType } from '@hono/node-server';
import { readFileSync } from 'node:fs';
import http, { createServer, type Server } from 'node:http';
import { eq } from 'drizzle-orm';
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import { config } from '../src/config.js';
import { models, usageEvents } from '../src/db/schema.js';
import { app, db, req, resetDb, userWithToken } from './helpers.js';

const wav = readFileSync('models/sherpa-onnx-moonshine-tiny-en-int8/test_wavs/0.wav');
const PROVIDERS = ['openai', 'anthropic', 'assemblyai'];

/** Per path: how long to wait before replying; no entry means never reply. */
let replies: Record<string, { after: number; body: unknown }> = {};
const hits: { path: string; model?: string; closed: boolean }[] = [];
let fake: Server;
let server: ServerType;
let port = 0;
const savedEnv = { ...process.env };
const savedUpstream = { ...config.upstream };

beforeAll(async () => {
  fake = createServer((rq, rs) => {
    const path = new URL(rq.url!, 'http://x').pathname;
    const hit = { path, model: undefined as string | undefined, closed: false };
    hits.push(hit);
    rs.on('close', () => (hit.closed = true));
    let body = '';
    rq.on('data', (d) => (body += d));
    rq.on('end', () => {
      hit.model = /name="model"\r\n\r\n([^\r]+)/.exec(body)?.[1];
      const reply = replies[path];
      if (!reply) return;
      setTimeout(() => {
        rs.writeHead(200, { 'content-type': 'application/json' });
        rs.end(JSON.stringify(reply.body));
      }, reply.after);
    });
  });
  await new Promise<void>((r) => fake.listen(0, '127.0.0.1', r));
  const base = `http://127.0.0.1:${(fake.address() as { port: number }).port}`;
  server = serve({ fetch: app.fetch, port: 0, hostname: '127.0.0.1' });
  await new Promise<void>((r) => server.once('listening', () => r()));
  port = (server.address() as { port: number }).port;
  for (const p of PROVIDERS) {
    process.env[`${p.toUpperCase()}_BASE_URL`] = p === 'openai' ? `${base}/v1` : base;
    process.env[`${p.toUpperCase()}_API_KEY`] = 'fake';
  }
});
afterAll(() => {
  server.close();
  fake.closeAllConnections();
  fake.close();
  process.env = { ...savedEnv };
});
beforeEach(async () => {
  await resetDb();
  replies = {};
  hits.length = 0;
});
afterEach(() => void Object.assign(config.upstream, savedUpstream));

/** Leaves only these models enabled, tried in the given order. */
async function chain(...ids: string[]) {
  await db.update(models).set({ enabled: false });
  for (const [i, id] of ids.entries()) await db.update(models).set({ enabled: true, fallbackOrder: i }).where(eq(models.id, id));
}

const eventsOf = async (userId: string) => (await db.select().from(usageEvents).where(eq(usageEvents.userId, userId))).map((e) => `${e.model} ${e.status}`);

function form(fields: Record<string, string>) {
  const f = new FormData();
  f.set('file', new Blob([wav], { type: 'audio/wav' }), 'a.wav');
  for (const [k, v] of Object.entries(fields)) f.set(k, v);
  return f;
}
const transcribe = (token: string, fields: Record<string, string>) => req('/v1/audio/transcriptions', { token, method: 'POST', body: form(fields) });
const chatBody = (model: string) => ({ model, messages: [{ role: 'user', content: 'hi' }] });

describe('upstream time budgets', () => {
  it('abandons a stalled speech provider and falls back', async () => {
    Object.assign(config.upstream, { sttAttemptMs: 200, sttChainMs: 10_000, sttLastMinMs: 5000 });
    await chain('openai/whisper-1', 'local/moonshine-tiny-en');
    const { token, user } = await userWithToken();
    const res = await transcribe(token, { model: 'openai/whisper-1' });
    expect(res.status).toBe(200);
    expect(res.headers.get('x-opstrellis-model')).toBe('local/moonshine-tiny-en');
    expect((await eventsOf(user.id)).sort()).toEqual(['local/moonshine-tiny-en ok', 'openai/whisper-1 error']);
  });

  it('shares one deadline across the chain and keeps a minimum for the last candidate', async () => {
    Object.assign(config.upstream, { sttAttemptMs: 500, sttChainMs: 5900, sttLastMinMs: 5000 });
    await chain('openai/gpt-transcribe', 'openai/gpt-4o-transcribe', 'openai/whisper-1', 'local/moonshine-tiny-en');
    const { token, user } = await userWithToken();
    const res = await transcribe(token, { model: 'openai/gpt-transcribe' });
    expect(res.status).toBe(200);
    // the second gets what the first left; the third is skipped, not tried with no time
    expect(hits.map((h) => h.model)).toEqual(['gpt-transcribe', 'gpt-4o-transcribe']);
    expect(await eventsOf(user.id)).toHaveLength(3);
  });

  it('gives the last speech candidate everything left of the deadline', async () => {
    Object.assign(config.upstream, { sttAttemptMs: 100, sttChainMs: 2000, sttLastMinMs: 100 });
    replies['/v1/audio/transcriptions'] = { after: 500, body: { text: 'late but fine' } };
    await chain('openai/whisper-1');
    const { token } = await userWithToken();
    expect((await transcribe(token, { model: 'openai/whisper-1' })).status).toBe(200);
  });

  it('spends one budget on all of AssemblyAI upload, create and polling', async () => {
    Object.assign(config.upstream, { sttChainMs: 1200, sttLastMinMs: 100 });
    replies['/v2/upload'] = { after: 300, body: { upload_url: 'https://cdn.example/a' } };
    replies['/v2/transcript'] = { after: 300, body: { id: 't1', status: 'queued' } };
    replies['/v2/transcript/t1'] = { after: 0, body: { id: 't1', status: 'processing' } };
    await chain('assemblyai/stt-3-7');
    const { token } = await userWithToken();
    const t0 = Date.now();
    expect((await transcribe(token, { model: 'assemblyai/stt-3-7' })).status).toBe(502);
    expect(Date.now() - t0).toBeLessThan(10_000);
    const polls = hits.length;
    await new Promise((r) => setTimeout(r, 1200));
    expect(hits).toHaveLength(polls);
  });

  it('limits a chat candidate that has a successor, and lets the last one take longer', async () => {
    Object.assign(config.upstream, { llmAttemptMs: 200, llmLastMs: 5000 });
    replies['/v1/messages'] = { after: 500, body: { content: [{ type: 'text', text: 'hello' }], usage: { input_tokens: 1, output_tokens: 1 } } };
    await chain('openai/gpt-6-luna', 'anthropic/claude-haiku-5-5');
    const { token, user } = await userWithToken();
    const res = await req('/v1/chat/completions', { token, json: chatBody('openai/gpt-6-luna') });
    expect(res.status).toBe(200);
    expect(res.headers.get('x-opstrellis-model')).toBe('anthropic/claude-haiku-5-5');
    const events = await db.select().from(usageEvents).where(eq(usageEvents.userId, user.id));
    expect(events.find((e) => e.status === 'error')!.inputTokens, 'the prompt of the call that was cut off counts').toBeGreaterThan(0);
  });
});

describe('a client that disconnects', () => {
  const open = (path: string, token: string, type: string, body: Buffer, chunked = false) => {
    const r = http.request({ host: '127.0.0.1', port, method: 'POST', path, headers: { authorization: `Bearer ${token}`, 'content-type': type, ...(chunked ? {} : { 'content-length': body.length }) } });
    r.on('error', () => {});
    r.end(body);
    return r;
  };
  async function openTranscription(token: string, model: string) {
    const encoded = new Response(form({ model }));
    return open('/v1/audio/transcriptions', token, encoded.headers.get('content-type')!, Buffer.from(await encoded.arrayBuffer()));
  }
  const openChat = async (token: string, model: string) => open('/v1/chat/completions', token, 'application/json', Buffer.from(JSON.stringify(chatBody(model))));
  // without a length the body limit replaces the request the handler sees
  const openChunkedChat = async (token: string, model: string) => open('/v1/chat/completions', token, 'application/json', Buffer.from(JSON.stringify(chatBody(model))), true);

  it.each([
    ['speech', openTranscription, ['openai/whisper-1', 'openai/gpt-4o-transcribe']],
    ['chat', openChat, ['openai/gpt-6-luna', 'anthropic/claude-haiku-5-5']],
    ['chunked chat', openChunkedChat, ['openai/gpt-6-luna', 'anthropic/claude-haiku-5-5']],
  ] as const)('is still counted for the running %s call, and no other model is tried', async (_, start, ids) => {
    replies['/v1/audio/transcriptions'] = { after: 400, body: { text: 'hello' } };
    replies['/v1/chat/completions'] = { after: 400, body: { choices: [{ message: { content: 'hello' } }], usage: { prompt_tokens: 7, completion_tokens: 1 } } };
    await chain(...ids);
    const { token, user } = await userWithToken();
    const left = await start(token, ids[0]);
    await vi.waitFor(() => expect(hits).toHaveLength(1), { timeout: 5000 });
    left.destroy();
    await vi.waitFor(async () => expect(await eventsOf(user.id)).toEqual([`${ids[0]} ok`]), { timeout: 5000 });

    Object.assign(config.upstream, { sttAttemptMs: 300, llmAttemptMs: 300 });
    replies = {};
    const stalled = await start(token, ids[0]);
    await vi.waitFor(() => expect(hits).toHaveLength(2), { timeout: 5000 });
    stalled.destroy();
    await vi.waitFor(async () => expect(await eventsOf(user.id)).toContain(`${ids[0]} error`), { timeout: 5000 });
    await new Promise((r) => setTimeout(r, 300));
    expect(hits).toHaveLength(2);
  });
});

describe('the self-hosted model and other languages', () => {
  it('refuses a non-English request instead of billing a wrong transcript', async () => {
    await chain('local/moonshine-tiny-en');
    const { token, user } = await userWithToken();
    expect((await transcribe(token, { language: 'de' })).status).toBe(502);
    expect(await eventsOf(user.id)).toEqual([]);
    expect((await transcribe(token, { language: 'en-GB' })).status).toBe(200);
  });
});
