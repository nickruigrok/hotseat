import { HotseatError } from "./error.ts";

export interface HotseatClientOptions {
  /** The host's address, such as `http://127.0.0.1:7420`. */
  baseUrl: string;
  /** Sent as a bearer token on every request. */
  apiKey?: string | undefined;
  /** The `fetch` to send requests with; the global one by default. */
  fetch?: typeof fetch;
}

/** A request body: JSON, or bytes sent as they are. */
export type Body = { json: unknown } | { bytes: Uint8Array<ArrayBuffer> };

/** Sends requests to one host; throws a {@link HotseatError} for any error answer. */
export interface Transport {
  request: (method: string, path: string, body?: Body) => Promise<Response>;
  /** Sends a request and reads its JSON answer, which the host shapes as `T`. */
  json: <T>(method: string, path: string, body?: unknown) => Promise<T>;
  /** Sends a request and reads its answer's bytes. */
  bytes: (method: string, path: string, body?: unknown) => Promise<Uint8Array>;
  /** The WebSocket address of `path`: `ws:` for an `http:` host, `wss:` for `https:`. */
  socketUrl: (path: string) => string;
}

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null;

/** The host answers errors with `{ "error": { "code", "message" } }`. */
const toError = async (response: Response): Promise<HotseatError> => {
  let body: unknown = null;
  try {
    body = await response.json();
  } catch {
    // Not JSON: a proxy's error page, say. The status says enough.
  }
  const error = isRecord(body) && isRecord(body.error) ? body.error : {};
  const code = typeof error.code === "string" ? error.code : "http_error";
  const message =
    typeof error.message === "string"
      ? error.message
      : `${response.status} ${response.statusText}`;
  return new HotseatError(response.status, code, message);
};

const TRAILING_SLASHES = /\/+$/u;

const jsonBody = (body: unknown): Body | undefined =>
  body === undefined ? undefined : { json: body };

export const createTransport = ({
  baseUrl,
  apiKey,
  fetch: send = globalThis.fetch,
}: HotseatClientOptions): Transport => {
  const root = baseUrl.replace(TRAILING_SLASHES, "");
  const auth: Record<string, string> =
    apiKey === undefined || apiKey === ""
      ? {}
      : { authorization: `Bearer ${apiKey}` };

  const init = (method: string, body: Body | undefined): RequestInit => {
    if (body === undefined) {
      return { headers: auth, method };
    }
    if ("bytes" in body) {
      return {
        body: body.bytes,
        headers: { ...auth, "content-type": "application/octet-stream" },
        method,
      };
    }
    return {
      body: JSON.stringify(body.json),
      headers: { ...auth, "content-type": "application/json" },
      method,
    };
  };

  const request = async (
    method: string,
    path: string,
    body?: Body
  ): Promise<Response> => {
    const response = await send(`${root}${path}`, init(method, body));
    if (!response.ok) {
      throw await toError(response);
    }
    return response;
  };

  const json = async <T>(
    method: string,
    path: string,
    body?: unknown
  ): Promise<T> => {
    const response = await request(method, path, jsonBody(body));
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- SAFETY: the host answers this path with T, as hotseat-proto defines it; the SDK trusts the host it was pointed at.
    return (await response.json()) as T;
  };

  const bytes = async (
    method: string,
    path: string,
    body?: unknown
  ): Promise<Uint8Array> => {
    const response = await request(method, path, jsonBody(body));
    return new Uint8Array(await response.arrayBuffer());
  };

  const socketUrl = (path: string): string => {
    const url = new URL(`${root}${path}`);
    url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
    return url.toString();
  };

  return { bytes, json, request, socketUrl };
};
