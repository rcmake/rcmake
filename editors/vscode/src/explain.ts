// SPDX-License-Identifier: MIT OR Apache-2.0

export type ExplainTargetRequest =
  | { readonly sourceUri: string; readonly target: string }
  | { readonly sourceUri: string; readonly position: { readonly line: number; readonly character: number } };

export function parseTargetArgument(value: unknown): Extract<ExplainTargetRequest, { target: string }> | undefined {
  if (typeof value !== 'object' || value === null || !('sourceUri' in value) || !('target' in value)) {
    return undefined;
  }
  const { sourceUri, target } = value;
  if (typeof sourceUri !== 'string' || !sourceUri.startsWith('file:') || sourceUri.length > 8192 ||
      typeof target !== 'string' || target.length === 0 || target.length > 4096 || /[\p{Cc}\p{Cs}]/u.test(target)) {
    return undefined;
  }
  return { sourceUri, target };
}

export function explainQuery(request: ExplainTargetRequest): string {
  const fields = new URLSearchParams({ sourceUri: request.sourceUri });
  if ('target' in request) {
    fields.set('target', request.target);
  } else {
    fields.set('line', String(request.position.line));
    fields.set('character', String(request.position.character));
  }
  return fields.toString();
}

export function parseExplainQuery(query: string): ExplainTargetRequest | undefined {
  if (query.length > 8192) {
    return undefined;
  }
  const fields = new URLSearchParams(query);
  const sourceUri = fields.get('sourceUri');
  if (!sourceUri?.startsWith('file:') || sourceUri.length > 8192) {
    return undefined;
  }
  if (fields.has('target')) {
    return parseTargetArgument({ sourceUri, target: fields.get('target') });
  }
  const line = fields.get('line');
  const character = fields.get('character');
  if (line === null || character === null || !/^\d+$/.test(line) || !/^\d+$/.test(character) ||
      !Number.isSafeInteger(Number(line)) || !Number.isSafeInteger(Number(character))) {
    return undefined;
  }
  return { sourceUri, position: { line: Number(line), character: Number(character) } };
}
