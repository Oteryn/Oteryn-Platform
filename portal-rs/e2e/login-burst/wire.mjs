// What a player reads from the answers of the Platform: pages, cookies, refusals and the grant.
import { verify } from 'node:crypto';

const entities = { amp: '&', lt: '<', gt: '>', quot: '"', apos: "'" };
const decode = text => text.replace(/&(?:#x([0-9a-f]+)|#(\d+)|(\w+));/gi, (match, hex, decimal, name) =>
  hex ? String.fromCodePoint(parseInt(hex, 16)) : decimal ? String.fromCodePoint(Number(decimal)) : entities[name] ?? match);
const attribute = (tag, name) => {
  const value = new RegExp(`\\s${name}="([^"]*)"`, 'i').exec(tag)?.[1];
  return value === undefined ? undefined : decode(value);
};

// The POST form of a page whose action has this path, with its hidden fields.
export function postForm(html, path) {
  for (const [, tag, content] of html.matchAll(/(<form\b[^>]*>)(.*?)<\/form>/gis)) {
    const action = attribute(tag, 'action');
    if (attribute(tag, 'method')?.toLowerCase() !== 'post' || action?.split('?')[0] !== path) continue;
    const fields = {};
    for (const [input] of content.matchAll(/<input\b[^>]*>/gi)) {
      if (attribute(input, 'type') === 'hidden') fields[attribute(input, 'name')] = attribute(input, 'value') ?? '';
    }
    return { action, fields };
  }
  return undefined;
}

export class CookieJar {
  #cookies = new Map();
  store(headers = []) {
    for (const header of headers) {
      const [pair, ...attributes] = header.split(';');
      const split = pair.indexOf('=');
      const name = pair.slice(0, split).trim();
      if (attributes.some(value => /^\s*max-age=0\s*$/i.test(value))) this.#cookies.delete(name);
      else this.#cookies.set(name, pair.slice(split + 1).trim());
    }
  }
  header() {
    return [...this.#cookies].map(([name, value]) => `${name}=${value}`).join('; ');
  }
}

// Gateway contract §11.2: the protocol 2 codes that a login can get, with their status.
const gatewayCodes = {
  NATIVE_LOGIN_REQUEST_MALFORMED: 400,
  NATIVE_LOGIN_UNSUPPORTED_VERSION: 400,
  NATIVE_LOGIN_AUTHENTICATION_REQUIRED: 401,
  NATIVE_LOGIN_OFFER_UNSUPPORTED: 409,
  NATIVE_LOGIN_ATTEMPT_CONFLICT: 409,
  NATIVE_LOGIN_CHARACTER_CONFLICT: 409,
  NATIVE_LOGIN_GRANT_EXPIRED: 409,
  NATIVE_LOGIN_RATE_LIMITED: 429,
  NATIVE_LOGIN_ROUTE_UNAVAILABLE: 503,
  NATIVE_LOGIN_UNAVAILABLE: 503,
  ADMISSION_ATTEMPT_RECONCILIATION_REQUIRED: 503,
};
const parse = body => {
  try {
    const value = JSON.parse(body);
    return value && typeof value === 'object' && !Array.isArray(value) ? value : undefined;
  } catch {
    return undefined;
  }
};
// Only a fixed vocabulary leaves this function, so no answer text reaches the report.
const word = value => typeof value === 'string' && /^[a-z_]{1,40}$/.test(value) ? value : undefined;

// Classifies an answer other than the expected one:
// `budget` is the admission budget of the gateway, `retry` a 503 that the contract names,
// `other` a well-formed answer that this run must not get, `malformed` anything else.
export function refusal(step, { status, body, headers }, attemptRef) {
  if (step === 'gateway') {
    const answer = parse(body);
    const code = answer?.error?.code;
    if (!Object.hasOwn(gatewayCodes, code ?? '') || gatewayCodes[code] !== status || answer.protocol_version !== 2 ||
        typeof answer.error.public_class !== 'string' || answer.attempt_ref !== attemptRef) {
      return { kind: 'malformed', code: 'unknown_body' };
    }
    if (status === 429) return { kind: headers['retry-after'] ? 'budget' : 'malformed', code };
    return { kind: status === 503 ? 'retry' : 'other', code };
  }
  if (step === 'characters' || step === 'ticket') {
    // Both routes answer 503 with an empty body while a dependency is unavailable.
    if (status === 503) return body === '' ? { kind: 'retry', code: 'unavailable' } : { kind: 'malformed', code: 'unknown_body' };
    if (status === 429) return { kind: 'other', code: 'rate_limited' };
  }
  if (step.startsWith('device ') || step === 'enroll') {
    if (status === 503) return { kind: 'retry', code: 'unavailable' };
    if (status === 429) return { kind: 'other', code: 'rate_limited' };
  }
  const code = word(parse(body)?.error);
  if (step === 'token' && !code) return { kind: 'malformed', code: 'unknown_body' };
  // No contract names a 5xx for the browser pages or the token route.
  return { kind: 'other', code: code ?? `http_${status}` };
}

const decimalSeconds = value => Number.isInteger(value) && value >= 1 && value <= 20;

// True only for the one grant that belongs to this player, attempt and route.
export function validGrant(body, { player, attemptRef, route, admissionKey }) {
  const answer = parse(body);
  const { grant } = answer ?? {};
  if (typeof grant?.token !== 'string' || grant.token.length > 4096) return false;
  const [header, payload, signature, ...rest] = grant.token.split('.');
  if (rest.length || !header || !payload || !signature) return false;
  const signed = verify(null, Buffer.from(`${header}.${payload}`), admissionKey, Buffer.from(signature, 'base64url'));
  if (!signed) return false;
  const claims = parse(Buffer.from(payload, 'base64url').toString());
  const names = parse(Buffer.from(header, 'base64url').toString());
  return answer.protocol_version === 2 && answer.attempt_ref === attemptRef &&
    answer.world_id === route.worldId && answer.channel_id === route.channelId &&
    answer.endpoint?.host === route.host && answer.endpoint?.port === route.port &&
    grant.profile === 'oteryn-pre-admission-v1' && decimalSeconds(grant.valid_for_seconds) &&
    names?.alg === 'Ed25519' && names.kid === route.keyId && names.typ === 'oteryn-admission+jwt' &&
    claims?.account_id === player.accountId && claims.character_id === player.characterId &&
    claims.attempt_ref === attemptRef && claims.world_id === route.worldId && claims.channel_id === route.channelId;
}
