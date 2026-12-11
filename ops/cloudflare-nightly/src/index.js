/**
 * maclean 夜间 CI 外部触发器 + 失败告警。
 *
 * 两条链路：
 *  1. scheduled（Cron Trigger 0 18 * * * UTC = 02:00 CST）：
 *     用 GITHUB_TOKEN 调 GitHub dispatch API，拉起 windows-ci.yml，
 *     inputs.include_ignored=true，等价原 schedule 夜间路径。
 *  2. fetch POST /hooks/gh：
 *     接收 GitHub 仓库 Webhook 的 workflow_run 事件，校验签名后，
 *     仅当本 workflow completed 且结论属于失败集合时转发飞书。
 *
 * 设计要点：不轮询 run 状态。Worker 等不起 4~5 分钟的 CI 时长，
 * 结论由 GitHub 主动回推；告警只推失败/取消/超时，成功不打扰。
 */

const ALERT_CONCLUSIONS = (env) =>
  (env.ALERT_CONCLUSIONS || 'failure,cancelled,timed_out')
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean);

function timingSafeEqual(a, b) {
  const enc = new TextEncoder();
  const A = enc.encode(a);
  const B = enc.encode(b);
  if (A.length !== B.length) return false;
  let diff = 0;
  for (let i = 0; i < A.length; i += 1) diff |= A[i] ^ B[i];
  return diff === 0;
}

async function verifyGithubSignature(secret, signatureHeader, rawBody) {
  if (!secret) return false;
  if (!signatureHeader || !signatureHeader.startsWith('sha256=')) return false;
  const enc = new TextEncoder();
  const key = await crypto.subtle.importKey(
    'raw',
    enc.encode(secret),
    { name: 'HMAC', hash: 'SHA-256' },
    false,
    ['sign'],
  );
  const sig = await crypto.subtle.sign('HMAC', key, enc.encode(rawBody));
  const hex = [...new Uint8Array(sig)]
    .map((b) => b.toString(16).padStart(2, '0'))
    .join('');
  return timingSafeEqual(`sha256=${hex}`, signatureHeader);
}

async function dispatchWorkflow(env, source) {
  const url =
    `https://api.github.com/repos/${env.REPO_OWNER}/${env.REPO_NAME}` +
    `/actions/workflows/${env.WORKFLOW_FILE}/dispatches`;
  const res = await fetch(url, {
    method: 'POST',
    headers: {
      Authorization: `Bearer ${env.GITHUB_TOKEN}`,
      Accept: 'application/vnd.github+json',
      'Content-Type': 'application/json',
      'User-Agent': 'maclean-nightly-worker',
      'X-GitHub-Api-Version': '2022-11-28',
    },
    body: JSON.stringify({
      ref: env.REF,
      inputs: { include_ignored: 'true' },
    }),
  });
  console.log(`[${source}] dispatch -> ${res.status}`);
  return res;
}

async function sendLark(env, text) {
  if (!env.LARK_WEBHOOK) {
    console.warn('[lark] LARK_WEBHOOK 未配置，告警仅记日志');
    return false;
  }
  const res = await fetch(env.LARK_WEBHOOK, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ msg_type: 'text', content: { text } }),
  });
  if (!res.ok) console.error(`[lark] webhook 返回 ${res.status}`);
  return res.ok;
}

async function handleGhWebhook(request, env) {
  const event = request.headers.get('x-github-event');
  if (event !== 'workflow_run') {
    return new Response(`ignored event: ${event}`, { status: 200 });
  }

  const raw = await request.text();
  const signature = request.headers.get('x-hub-signature-256') || '';
  if (!(await verifyGithubSignature(env.GH_WEBHOOK_SECRET, signature, raw))) {
    return new Response('bad signature', { status: 403 });
  }

  let payload;
  try {
    payload = JSON.parse(raw);
  } catch {
    return new Response('bad json', { status: 400 });
  }

  const run = payload.workflow_run;
  if (!run) return new Response('ping', { status: 200 });
  if (payload.repository?.full_name !== `${env.REPO_OWNER}/${env.REPO_NAME}`) {
    return new Response('other repository', { status: 200 });
  }
  if (run.name !== env.WORKFLOW_NAME) {
    return new Response('other workflow', { status: 200 });
  }
  if (payload.action !== 'completed') {
    return new Response(`action=${payload.action}`, { status: 200 });
  }
  if (!ALERT_CONCLUSIONS(env).includes(run.conclusion)) {
    return new Response(`conclusion=${run.conclusion} ok`, { status: 200 });
  }

  const text = [
    `❌ maclean Windows CI ${run.conclusion}`,
    `工作流：${run.name} #${run.run_number}`,
    `分支：${run.head_branch}　触发：${run.event}`,
    `结论：${run.conclusion}`,
    `链接：${run.html_url}`,
  ].join('\n');
  await sendLark(env, text);
  return new Response('alert sent', { status: 200 });
}

export default {
  async scheduled(_event, env, _ctx) {
    const res = await dispatchWorkflow(env, 'cron');
    if (!res.ok) {
      const body = await res.text();
      console.error(`[cron] dispatch failed: ${res.status} ${body}`);
    }
  },

  async fetch(request, env) {
    const url = new URL(request.url);

    if (request.method === 'GET' && url.pathname === '/') {
      return new Response('maclean-nightly ok\n', {
        headers: { 'Content-Type': 'text/plain' },
      });
    }

    if (request.method === 'POST' && url.pathname === '/dispatch') {
      // 手动补跑入口；配了 MANUAL_SECRET 就校验，没配则仅本地开发可用。
      if (env.MANUAL_SECRET && request.headers.get('x-manual-secret') !== env.MANUAL_SECRET) {
        return new Response('forbidden', { status: 403 });
      }
      const res = await dispatchWorkflow(env, 'manual');
      return new Response(`dispatch -> ${res.status}`, {
        status: res.ok ? 200 : 502,
      });
    }

    if (request.method === 'POST' && url.pathname === '/hooks/gh') {
      return handleGhWebhook(request, env);
    }

    return new Response('not found', { status: 404 });
  },
};
