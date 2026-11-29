import { test, beforeEach, afterEach } from "node:test";
import assert from "node:assert/strict";
import worker, { type Env } from "../src/index.ts";

const OWNER = "owner1@gmail.com";
const PLATFORM = "automated@airbnb.com";
const PLATFORM_PASS = "mx.cloudflare.net; dkim=pass header.i=@email.airbnb.com header.s=s20150428";
const OWNER_PASS = "mx.cloudflare.net; dkim=pass header.d=gmail.com";

type Put = { key: string; value: string; options: { expirationTtl: number } };

function makeEnv(overrides: { putError?: Error } = {}) {
  const puts: Put[] = [];
  const env = {
    MAIL: {
      put: async (key: string, value: string, options: { expirationTtl: number }) => {
        if (overrides.putError) throw overrides.putError;
        puts.push({ key, value, options });
      },
    },
    OWNER_EMAILS: `${OWNER}, other@example.com`,
    FORWARD_TO: "human@example.com",
    PLATFORM_SENDER: PLATFORM,
    GITHUB_REPO: "1000milestare/aloof-innkeep",
    GITHUB_WORKFLOW: "run.yml",
    GITHUB_REF: "main",
    GITHUB_TOKEN: "token",
  } as unknown as Env;
  return { env, puts };
}

function makeMessage(opts: {
  from: string;
  auth?: string | null;
  raw?: string;
  rawSize?: number;
  forwardError?: Error;
}) {
  const headers = new Map<string, string>();
  headers.set("from", opts.from);
  if (opts.auth) headers.set("authentication-results", opts.auth);
  const forwarded: string[] = [];
  const raw = opts.raw ?? "Subject: Checkout\r\n\r\ncheckout HMTEST12345 13:00\r\n";
  const message = {
    headers: { get: (name: string) => headers.get(name.toLowerCase()) ?? null },
    rawSize: opts.rawSize ?? raw.length,
    raw,
    forward: async (to: string) => {
      if (opts.forwardError) throw opts.forwardError;
      forwarded.push(to);
    },
  };
  return { message: message as unknown as ForwardableEmailMessage, forwarded };
}

function makeCtx() {
  const pending: Promise<unknown>[] = [];
  const ctx = { waitUntil: (p: Promise<unknown>) => pending.push(p) } as unknown as ExecutionContext;
  return { ctx, settle: () => Promise.all(pending) };
}

type Call = { url: string; init: RequestInit };
let calls: Call[];
let fetchStatus: number;
const realFetch = globalThis.fetch;
const realLog = console.log;
const realWarn = console.warn;
const realError = console.error;

beforeEach(() => {
  calls = [];
  fetchStatus = 204;
  globalThis.fetch = (async (url: string, init: RequestInit) => {
    calls.push({ url: String(url), init });
    return new Response(null, { status: fetchStatus });
  }) as typeof fetch;
  console.log = () => {};
  console.warn = () => {};
  console.error = () => {};
});

afterEach(() => {
  globalThis.fetch = realFetch;
  console.log = realLog;
  console.warn = realWarn;
  console.error = realError;
});

test("trusted owner mail is stored, forwarded, and dispatches the sync", async () => {
  const { env, puts } = makeEnv();
  const { message, forwarded } = makeMessage({ from: OWNER, auth: OWNER_PASS });
  const { ctx, settle } = makeCtx();

  await worker.email(message, env, ctx);
  await settle();

  assert.equal(puts.length, 1);
  assert.match(puts[0].key, /^mail:\d+:[0-9a-f-]+$/);
  assert.equal(puts[0].options.expirationTtl, 60 * 60 * 24 * 120);
  assert.match(puts[0].value, /checkout HMTEST12345 13:00/);
  assert.deepEqual(forwarded, ["human@example.com"]);
  assert.equal(calls.length, 1);
  assert.equal(
    calls[0].url,
    "https://api.github.com/repos/1000milestare/aloof-innkeep/actions/workflows/run.yml/dispatches",
  );
  assert.equal(calls[0].init.method, "POST");
  assert.deepEqual(JSON.parse(String(calls[0].init.body)), { ref: "main" });
});

test("platform mail with aligned DKIM is accepted like owner mail", async () => {
  const { env, puts } = makeEnv();
  const { message } = makeMessage({ from: `Airbnb <${PLATFORM}>`, auth: PLATFORM_PASS });
  const { ctx, settle } = makeCtx();

  await worker.email(message, env, ctx);
  await settle();

  assert.equal(puts.length, 1);
  assert.equal(calls.length, 1);
});

test("untrusted sender is forwarded but not stored or dispatched", async () => {
  const { env, puts } = makeEnv();
  const { message, forwarded } = makeMessage({ from: "guest@example.com", auth: OWNER_PASS });
  const { ctx, settle } = makeCtx();

  await worker.email(message, env, ctx);
  await settle();

  assert.equal(puts.length, 0);
  assert.equal(calls.length, 0);
  assert.deepEqual(forwarded, ["human@example.com"]);
});

test("trusted sender with misaligned DKIM is not acted on", async () => {
  const { env, puts } = makeEnv();
  const { message, forwarded } = makeMessage({
    from: OWNER,
    auth: "mx.cloudflare.net; dkim=fail header.d=gmail.com",
  });
  const { ctx, settle } = makeCtx();

  await worker.email(message, env, ctx);
  await settle();

  assert.equal(puts.length, 0);
  assert.equal(calls.length, 0);
  assert.equal(forwarded.length, 1);
});

test("a failed KV write skips dispatch but still forwards and does not throw", async () => {
  const { env } = makeEnv({ putError: new Error("kv down") });
  const { message, forwarded } = makeMessage({ from: OWNER, auth: OWNER_PASS });
  const { ctx, settle } = makeCtx();

  await worker.email(message, env, ctx);
  await settle();

  assert.equal(calls.length, 0);
  assert.equal(forwarded.length, 1);
});

test("a failed forward does not stop storage or dispatch", async () => {
  const { env, puts } = makeEnv();
  const { message } = makeMessage({
    from: OWNER,
    auth: OWNER_PASS,
    forwardError: new Error("unverified destination"),
  });
  const { ctx, settle } = makeCtx();

  await worker.email(message, env, ctx);
  await settle();

  assert.equal(puts.length, 1);
  assert.equal(calls.length, 1);
});

test("oversized trusted mail is not stored or dispatched, but is forwarded", async () => {
  const { env, puts } = makeEnv();
  const { message, forwarded } = makeMessage({
    from: OWNER,
    auth: OWNER_PASS,
    rawSize: 1024 * 1024 + 1,
  });
  const { ctx, settle } = makeCtx();

  await worker.email(message, env, ctx);
  await settle();

  assert.equal(puts.length, 0);
  assert.equal(calls.length, 0);
  assert.equal(forwarded.length, 1);
});

test("a rejected dispatch is logged and does not reject the handler", async () => {
  fetchStatus = 500;
  const { env, puts } = makeEnv();
  const { message } = makeMessage({ from: OWNER, auth: OWNER_PASS });
  const { ctx, settle } = makeCtx();

  await worker.email(message, env, ctx);
  await settle();

  assert.equal(puts.length, 1);
  assert.equal(calls.length, 1);
});
