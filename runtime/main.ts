import { createInterface } from 'node:readline';
import { runClaudeBackend } from './claude_backend.ts';
import { runOpenAIBackend } from './openai_backend.ts';
import type { BackendContext, ProviderConfig, StartMessage } from './provider.ts';

const lines = createInterface({ input: process.stdin });
const controller = new AbortController();
const pending = new Map<number, { resolve: (value: unknown) => void; reject: (error: Error) => void }>();
let sequence = 0;
let activeConfig: ProviderConfig | undefined;

const emit = (value: unknown) => process.stdout.write(JSON.stringify(value) + '\n');
const sanitize = (value: unknown) => {
  const secrets: Array<string | undefined> = [
    activeConfig?.api_key,
    activeConfig && activeConfig.backend === 'claude' ? activeConfig.auth_token : undefined,
    activeConfig && activeConfig.backend !== 'claude' ? activeConfig.auth_account_id : undefined,
    process.env.ANTHROPIC_API_KEY,
    process.env.ANTHROPIC_AUTH_TOKEN,
  ];
  return secrets
    .filter((s): s is string => Boolean(s))
    .reduce<string>((text, secret) => text.replaceAll(secret, '[REDACTED]'), String(value));
};

function rpc(type: string, value: Record<string, unknown> = {}, signal = controller.signal): Promise<unknown> {
  signal.throwIfAborted();
  const id = ++sequence;
  return new Promise((resolve, reject) => {
    const abort = () => {
      pending.delete(id);
      emit({ type: 'cancel-tool', id });
      reject(new Error('Operation canceled'));
    };
    signal.addEventListener('abort', abort, { once: true });
    pending.set(id, {
      resolve: result => {
        signal.removeEventListener('abort', abort);
        resolve(result);
      },
      reject: error => {
        signal.removeEventListener('abort', abort);
        reject(error);
      },
    });
    emit({ type, id, ...value });
  });
}

async function run(start: StartMessage) {
  activeConfig = start.config;
  const ctx: BackendContext = {
    emit,
    rpc,
    sanitize,
    signal: controller.signal,
  };
  const outcome =
    start.config.backend === 'claude'
      ? await runClaudeBackend(start, start.config, ctx)
      : await runOpenAIBackend(start, start.config, ctx);

  emit({
    type: 'result',
    text: outcome.text,
    tool_calls: outcome.tool_calls,
    steps: outcome.steps,
    budget_exhausted: outcome.budget_exhausted,
    ...(outcome.turn_state ? { turn_state: outcome.turn_state } : {}),
  });
}

let started = false;
lines.on('line', line => {
  try {
    const message = JSON.parse(line);
    if (!started) {
      started = true;
      void run(message)
        .catch(error => emit({ type: 'error', message: sanitize(error?.message ?? error) }))
        .finally(() => {
          controller.abort();
          lines.close();
          process.stdin.destroy();
        });
    } else {
      const callback = pending.get(message.id);
      pending.delete(message.id);
      if (message.error) callback?.reject(new Error(message.error));
      else callback?.resolve(message.result);
    }
  } catch {
    controller.abort(new Error('Invalid runtime protocol'));
  }
});
lines.on('close', () => controller.abort(new Error('Runtime input closed')));
for (const sig of ['SIGTERM', 'SIGINT'] as const) {
  process.on(sig, () => {
    controller.abort(new Error(`Runtime received ${sig}`));
  });
}
