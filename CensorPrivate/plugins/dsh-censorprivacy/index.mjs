import { requestJSON, requestChat, tlsJSON } from './transport.mjs';
import { chatJSON } from './openai-chat.mjs';
import { cliOutput } from './cli-output.mjs';
import { registerPrivacyBridge } from './privacy-host.mjs';
import { open } from 'node:fs/promises';
import { constants } from 'node:fs';

export const name = 'censorprivacy';
export const inject = ['llm', 'tools'];
const ref = /^(?:<CP_[A-Z][A-Z0-9_]*_[a-z0-9]{8}>|~P[A-Z]{10,}|~[A-Z]{5,10}|[A-Z]{3,5})$/;
const error = code => Object.assign(new Error(`CensorPrivacy: ${code}`), { code });
const operations = ['sum', 'mean', 'min', 'max', 'aggregate', 'date_diff'];
const object = value => value !== null && typeof value === 'object' && !Array.isArray(value);
const keys = (value, allowed) => object(value) && Object.keys(value).every(key => allowed.includes(key));
const programName = /^private_[a-z][a-z0-9_]{0,55}$/;
const canonicalRef = /^<CP_[A-Z][A-Z0-9_]*_[a-z0-9]{8}>$/;
const efforts = ['off', 'low', 'high', 'max'];
const refsValid = (refs, pattern) => Array.isArray(refs) && refs.length >= 1 && refs.length <= 256 &&
  refs.every(value => typeof value === 'string' && pattern.test(value));

function programs(catalog = []) {
  if (!Array.isArray(catalog) || catalog.length > 33) throw error('PRIVATE_TOOLS_CATALOG_INVALID');
  const found = new Map();
  for (const item of catalog) {
    if (keys(item, ['name', 'kind']) && item.kind === 'builtin' && item.name === 'private_compute') continue;
    if (!keys(item, ['name', 'kind', 'description', 'output']) || item.kind !== 'program' ||
        typeof item.name !== 'string' || !programName.test(item.name) || item.name === 'private_compute' ||
        typeof item.description !== 'string' || !item.description.trim() || item.description.trim().length > 512 ||
        !['order', 'values'].includes(item.output) || found.has(item.name)) throw error('PRIVATE_TOOLS_CATALOG_INVALID');
    found.set(item.name, item);
  }
  return found;
}

function validateComputeArguments(args) {
  if (!keys(args, ['operation', 'refs', 'options']) || !operations.includes(args.operation) ||
      !Array.isArray(args.refs) || !args.refs.length || args.refs.length > 256 ||
      args.refs.some(value => typeof value !== 'string' || !ref.test(value))) throw error('REFERENCES_REQUIRED');
  const options = args.options === undefined ? {} : args.options;
  if (!object(options)) throw error('COMPUTE_OPTIONS_INVALID');
  if (args.operation === 'date_diff') {
    if (args.refs.length !== 2) throw error('DATE_DIFF_REQUIRES_TWO_DATE_REFERENCES');
    if (!keys(options, ['unit']) || (options.unit !== undefined && options.unit !== 'days')) throw error('COMPUTE_OPTIONS_INVALID');
  } else if (args.operation === 'aggregate') {
    if (!keys(options, ['operations']) || (options.operations !== undefined &&
        (!Array.isArray(options.operations) || !options.operations.length || options.operations.length > 256 ||
         options.operations.some(value => !['sum', 'mean', 'min', 'max'].includes(value))))) throw error('COMPUTE_OPTIONS_INVALID');
  } else if (Object.keys(options).length) throw error('COMPUTE_OPTIONS_INVALID');
}

async function receipt(config, event) {
  if (!config.receiptFile) return;
  const file = await open(config.receiptFile, constants.O_WRONLY | constants.O_CREAT | constants.O_APPEND | constants.O_NOFOLLOW | constants.O_NONBLOCK, 0o600);
  try {
    const info = await file.stat();
    if (!info.isFile() || info.uid !== process.getuid() || (info.mode & 0o077) || info.size > 1024 * 1024) throw error('RECEIPT_FILE_INVALID');
    await file.writeFile(JSON.stringify({ ...event, timestamp: new Date().toISOString() }) + '\n');
  } finally { await file.close(); }
}

export function privateResult(result, operation) {
  if (!keys(result, ['operation', 'results', 'result', 'entity_type', 'unit']) || result.operation !== operation ||
      !object(result.results) || !Object.keys(result.results).length ||
      Object.entries(result.results).some(([key, value]) => !['sum', 'mean', 'min', 'max', 'date_diff'].includes(key) || typeof value !== 'string' || !ref.test(value)) ||
      !['MONEY', 'NUMBER', 'DURATION'].includes(result.entity_type) ||
      (result.unit !== undefined && !['CNY', 'USD', 'EUR', 'GBP', 'JPY', 'days'].includes(result.unit)) ||
      (result.result !== undefined && !Object.values(result.results).includes(result.result))) throw error('PRIVATE_RESULT_REQUIRED');
  return result;
}

function text(blocks) {
  if (!Array.isArray(blocks) || blocks.some(block => !keys(block, ['type', 'text']) || block.type !== 'text' || typeof block.text !== 'string')) throw error('UNSUPPORTED_CONTENT');
  return blocks.map(block => block.text).join('\n');
}
export function serialize(options, config) {
  const effort = options.reasoningEffort ?? config.reasoningEffort;
  if (effort !== undefined && (typeof effort !== 'string' || !effort.trim())) throw error('UNSUPPORTED_OPTION');
  const deepseek = typeof options.model === 'string' && options.model.startsWith('deepseek-');
  const disabled = ['off', 'none'].includes(effort);
  const thinking = options.thinking ?? config.thinking ?? (deepseek && effort !== undefined ? { type: disabled ? 'disabled' : 'enabled' } : undefined);
  const template = options.chatTemplateKwargs ?? config.chatTemplateKwargs;
  if (!Array.isArray(options.messages) || (options.system !== undefined && typeof options.system !== 'string')) throw error('UNSUPPORTED_CONTENT');
  const messages = [];
  if (options.system !== undefined) messages.push({ role: 'system', content: options.system });
  for (const message of options.messages) {
    if (!['system', 'user', 'assistant', 'tool'].includes(message.role)) throw error('UNSUPPORTED_CONTENT');
    const blocks = message.content;
    if (!Array.isArray(blocks)) throw error('UNSUPPORTED_CONTENT');
    if (message.role === 'tool') {
      // DSH 0.2.2 promotes tool results to first-class messages. Keep the
      // earlier nested tool-result projection below for existing profiles.
      if (typeof message.toolCallId !== 'string' || !message.toolCallId ||
          (message.isError !== undefined && typeof message.isError !== 'boolean')) throw error('UNSUPPORTED_CONTENT');
      messages.push({ role: 'tool', tool_call_id: message.toolCallId, content: text(blocks) });
    } else if (message.role === 'assistant') {
      const calls = blocks.filter(block => block.type === 'tool-call');
      const reasoning = blocks.filter(block => block.type === 'reasoning');
      if (reasoning.some(block => !keys(block, ['type', 'text']) || typeof block.text !== 'string')) throw error('UNSUPPORTED_CONTENT');
      if (calls.some(call => !keys(call, ['type', 'id', 'name', 'arguments']) || ![call.id, call.name, call.arguments].every(value => typeof value === 'string'))) throw error('UNSUPPORTED_CONTENT');
      const content = text(blocks.filter(block => !['tool-call', 'reasoning'].includes(block.type)));
      messages.push({ role: 'assistant', content: content || null,
        ...(reasoning.length ? { reasoning_content: reasoning.map(block => block.text).join('') } : {}),
        ...(calls.length ? { tool_calls: calls.map(call => ({ id: call.id, type: 'function', function: { name: call.name, arguments: call.arguments } })) } : {}) });
    } else {
      let pending = [];
      const flush = () => { if (pending.length) { messages.push({ role: message.role, content: text(pending) }); pending = []; } };
      for (const block of blocks) {
        if (block.type === 'tool-result') {
          if (!keys(block, ['type', 'toolCallId', 'content', 'isError']) || typeof block.toolCallId !== 'string') throw error('UNSUPPORTED_CONTENT');
          flush(); messages.push({ role: 'tool', tool_call_id: block.toolCallId, content: text(block.content) });
        }
        else pending.push(block);
      }
      flush();
    }
  }
  // DSH may add agent-scoped tools after the global restriction was applied.
  // Keep the actual model-facing catalog consistent with the execution guard.
  const allowed = config.privateToolNames ?? new Set(['private_compute', ...programs(config.privateTools).keys()]);
  const tools = config.privateToolsOnly === true ? options.tools?.filter(tool => allowed.has(tool.name)) : options.tools;
  return { model: options.model, messages, stream: config.mode !== 'tls',
    ...(thinking === undefined ? {} : { thinking }),
    ...(template === undefined ? {} : { chat_template_kwargs: template }),
    ...(effort === undefined || deepseek && disabled ? {} : { reasoning_effort: effort }),
    ...(tools?.length ? { tools: tools.map(tool => ({ type: 'function', function: { name: tool.name, description: tool.description, parameters: tool.parameters } })) } : {}),
    max_tokens: options.maxTokens ?? config.maxTokens ?? 256000,
    ...(options.temperature === undefined ? {} : { temperature: options.temperature }),
    ...(options.stop === undefined ? {} : { stop: options.stop }) };
}

export class PrivacyAdapter {
  constructor(config) { this.config = config; this.display = cliOutput(config.cliStream); }
  providerInfo(provider) { return { id: provider, name: 'CensorPrivacy' }; }
  providerRetryPolicy() { return undefined; }
  imageRequestPricing() { return undefined; }
  imageRequestTarget(_provider, _model, image) { return { width: image.width, height: image.height, maxBytes: image.bytes }; }
  async listModels(provider) { return [{ provider, id: this.config.model, name: this.config.model, inputModalities: ['text'] }]; }
  async resolveModel(provider, model) {
    if (model !== this.config.model) throw error('MODEL_NOT_CONFIGURED');
    const supported = [...new Set([...(this.config.reasoningEfforts ?? (model.startsWith('deepseek-') ? efforts : [])),
      ...(this.config.reasoningEffort === undefined ? [] : [this.config.reasoningEffort])])];
    return { provider, id: model, name: model, inputModalities: ['text'],
      context: { contextWindow: this.config.contextWindow ?? 1048576 }, defaultMaxTokens: this.config.maxTokens ?? 256000,
      ...(supported.length ? { reasoning: { efforts: supported.map(id => ({ id, name: id })),
        ...(this.config.reasoningEffort === undefined ? {} : { defaultEffort: this.config.reasoningEffort }) } } : {}) };
  }
  async prepareCall(provider, model) { return { model: await this.resolveModel(provider, model), stream: options => this.stream(options) }; }
  async *stream(options) {
    const config = this.config;
    let index = 0, content = '', blockType, toolCalls = 0;
    try {
      const body = serialize(options, config);
      // The Harness loop stamps the real session on each call. Keep it out of
      // the model payload; title/compaction calls are auxiliary, not chat turns.
      const session = options.sessionId ?? config.conversationSession;
      const conversation = session && !options.purpose
        ? { agent: 'deepseek-harness', session: String(session) } : undefined;
      const events = config.mode === 'tls' ? chatJSON(await tlsJSON(config, body, options.signal))
        : requestChat(`${config.baseURL.replace(/\/$/, '')}/v1/chat/completions`, body,
          { token: process.env.CENSORPRIVACY_TOKEN, timeoutMs: config.timeoutMs, signal: options.signal, conversation });
      for await (const event of events) {
        await this.display(event);
        if (event.type === 'text' || event.type === 'reasoning') {
          if (blockType && blockType !== event.type) {
            yield { type: 'block-end', index: index++, block: { type: blockType, text: content } };
            blockType = undefined;
          }
          if (!blockType) {
            blockType = event.type; content = '';
            yield { type: 'block-start', index, blockType };
          }
          content += event.text;
          yield { type: blockType === 'reasoning' ? 'reasoning-delta' : 'text-delta', index, text: event.text };
        } else if (event.type === 'tool-call') {
          if (blockType) {
            yield { type: 'block-end', index: index++, block: { type: blockType, text: content } };
            blockType = undefined;
          }
          const block = { type: 'tool-call', id: event.id, name: event.name, arguments: event.arguments };
          yield { type: 'block-start', index, blockType: 'tool-call' };
          yield { type: 'tool-call-delta', index, id: block.id, name: block.name, argumentsDelta: block.arguments };
          yield { type: 'block-end', index: index++, block };
          toolCalls++;
        } else if (event.type === 'usage') {
          yield { type: 'usage', usage: { inputTokens: event.inputTokens, outputTokens: event.outputTokens } };
        } else if (event.type === 'finish') {
          if (blockType) yield { type: 'block-end', index, block: { type: blockType, text: content } };
          await receipt(config, { event: 'model_response', mode: config.mode, tool_calls: toolCalls });
          yield { type: 'finish', reason: { kind: event.reason === 'tool_calls' ? 'tool-calls' : event.reason === 'length' ? 'max-tokens' : 'stop' } };
        }
      }
    } catch (failure) {
      if (['UNSUPPORTED_CONTENT', 'UNSUPPORTED_OPTION'].includes(failure?.code)) throw failure;
      if (failure?.message === 'response_invalid') throw error('UNSUPPORTED_RESPONSE');
      throw error(/^upstream_http_[0-9]{3}(?:_[a-z_]+)?$/.test(failure?.message) ? failure.message.toUpperCase() : 'PRIVACY_TRANSPORT_FAILED');
    }
  }
}

export function apply(ctx, supplied) {
  const config = { timeoutMs: 300000, maxTokens: 256000, contextWindow: 1048576, privateToolsOnly: false, ...supplied };
  if (!['gateway', 'tls'].includes(config.mode) || !config.baseURL || !config.model || !config.broker || !process.env.CENSORPRIVACY_TOKEN) throw error('CONFIGURATION_REQUIRED');
  if (config.mode === 'gateway' && !/^http:\/\/127\.0\.0\.1:\d+$/.test(config.baseURL)) throw error('LOCAL_GATEWAY_REQUIRED');
  if (!/^http:\/\/127\.0\.0\.1:\d+$/.test(config.broker)) throw error('LOCAL_BROKER_REQUIRED');
  if (![config.timeoutMs, config.maxTokens, config.contextWindow].every(value => Number.isSafeInteger(value) && value > 0) || config.timeoutMs > 2147483647) throw error('CONFIGURATION_INVALID');
  if (config.mode === 'tls' && ['executable', 'nativeLibrary', 'tokenFile', 'runStateFile', 'workspace'].some(key => !config[key])) throw error('TLS_CONFIGURATION_REQUIRED');
  if (config.conversationSession !== undefined && (typeof config.conversationSession !== 'string' || !/^[A-Za-z0-9_.:-]{1,128}$/.test(config.conversationSession))) throw error('CONFIGURATION_INVALID');
  if (typeof config.privateToolsOnly !== 'boolean') throw error('CONFIGURATION_INVALID');
  if (config.reasoningEfforts !== undefined && (!Array.isArray(config.reasoningEfforts) || config.reasoningEfforts.some(value => typeof value !== 'string' || !value.trim()))) throw error('CONFIGURATION_INVALID');
  if (config.reasoningEffort !== undefined && (typeof config.reasoningEffort !== 'string' || !config.reasoningEffort.trim())) throw error('CONFIGURATION_INVALID');
  const localPrograms = programs(config.privateTools);
  config.privateToolNames = new Set(['private_compute', ...localPrograms.keys()]);
  ctx.llm.registerAdapter(['censorprivacy'], new PrivacyAdapter(config));
  ctx.tools.register({
    name: 'private_compute',
    description: 'Compute only when the user requests arithmetic. Use current private references only; copy each complete reference, including leading < and trailing >. date_diff requires exactly two DATE references and returns the second date minus the first in days. There is no implicit today/current-date operand: if a date is missing, ask the user instead of guessing. sum/mean/min/max accept numeric references and no options; aggregate optionally accepts operations. Never invent references or send raw operands. Results remain private references.',
    parameters: { type: 'object', properties: {
      operation: { type: 'string', enum: ['sum', 'mean', 'min', 'max', 'aggregate', 'date_diff'] },
      refs: { type: 'array', items: { type: 'string', pattern: (config.mode === 'tls' ? ref : canonicalRef).source }, minItems: 1, maxItems: 256 },
      options: { type: 'object', description: 'Omit for sum/mean/min/max. date_diff: optional unit days only. aggregate: optional operations only. No other keys are supported.',
        properties: { unit: { type: 'string', enum: ['days'] },
          operations: { type: 'array', items: { type: 'string', enum: ['sum', 'mean', 'min', 'max'] }, minItems: 1, maxItems: 256 } },
        additionalProperties: false },
    }, required: ['operation', 'refs'], additionalProperties: false },
    output: { schema: { type: 'object', additionalProperties: true }, render: (_args, value) => [{ type: 'text', text: JSON.stringify(value) }] },
    async execute(args, exec) {
      validateComputeArguments(args);
      const result = privateResult(await requestJSON(`${config.broker}/v1/private_compute`, args,
        { token: process.env.CENSORPRIVACY_TOKEN, timeoutMs: config.timeoutMs, signal: exec.signal }), args.operation);
      await receipt(config, { event: 'private_compute', operation: args.operation, ref_count: args.refs.length, result_count: Object.keys(result.results).length, arguments_are_references: true, results_are_references: true });
      return result;
    },
  });
  for (const tool of localPrograms.values()) {
    const inputPattern = config.mode === 'tls' ? ref : canonicalRef;
    ctx.tools.register({
      name: tool.name,
      description: tool.description.trim() + ' Use current private references only. Copy complete references; never pass raw values. Results are private references.',
      parameters: { type: 'object', properties: {
        refs: { type: 'array', items: { type: 'string', pattern: inputPattern.source }, minItems: 1, maxItems: 256 },
      }, required: ['refs'], additionalProperties: false },
      output: { schema: { type: 'object', additionalProperties: true }, render: (_args, value) => [{ type: 'text', text: JSON.stringify(value) }] },
      async execute(args, exec) {
        if (!keys(args, ['refs']) || !refsValid(args.refs, inputPattern)) throw error('REFERENCES_REQUIRED');
        const result = await requestJSON(`${config.broker}/v1/private_tools/${tool.name}`, args,
          { token: process.env.CENSORPRIVACY_TOKEN, timeoutMs: config.timeoutMs, signal: exec.signal });
        if (!keys(result, ['refs']) || !refsValid(result.refs, canonicalRef) ||
            (tool.output === 'order' && result.refs.length !== args.refs.length)) throw error('PRIVATE_RESULT_REQUIRED');
        await receipt(config, { event: 'private_tool', tool: tool.name, ref_count: args.refs.length, result_count: result.refs.length, arguments_are_references: true, results_are_references: true });
        return result;
      },
    });
  }
  if (config.privateToolsOnly) {
    ctx.on('agent/created', ({ agent }) => agent.ctx.tools.restrict({ allow: [...config.privateToolNames] }));
    ctx.tools.guard(exec => config.privateToolNames.has(exec.name) ? undefined : 'CensorPrivacy: PRIVATE_TOOLS_ONLY');
  }
  if (ctx.inject) registerPrivacyBridge(ctx, config);
}
