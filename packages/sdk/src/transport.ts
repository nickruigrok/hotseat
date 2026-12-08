import { HotseatError } from "./error.ts";

export interface HotseatClientOptions {
  /** The host's address, such as `http://127.0.0.1:7420`. */
  baseUrl: string;
  /** Sent as a bearer token on every request. */
  apiKey?: string | undefined;
  /** The `fetch` to send requests with; the global one by default. */
  fetch?: typeof fetch;
}

/** Sends requests to one host; throws a {@link HotseatError} for any error answer. */
export interface Transport {
  request: (method: string, path: string, body?: unknown) => Promise<Response>;
  /** Sends a request and reads its JSON answer, which the host shapes as `T`. */
  json: <T>(method: string, path: string, body?: unknown) => Promise<T>;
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

export const createTransport = ({
  baseUrl,
  apiKey,
  fetch: send = globalThis.fetch,
}: HotseatClientOptions): Transport => {
  const root = baseUrl.replace(/\/+$/u, "");
  const auth: Record<string, string> =
    apiKey === undefined || apiKey === ""
      ? {}
      : { authorization: `Bearer ${apiKey}` };

  const request = async (
    method: string,
    path: string,
    body?: unknown
  ): Promise<Response> => {
    const init: RequestInit =
      body === undefined
        ? { headers: auth, method }
        : {
            body: JSON.stringify(body),
            headers: { ...auth, "content-type": "application/json" },
            method,
          };
    const response = await send(`${root}${path}`, init);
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
    const response = await request(method, path, body);
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- SAFETY: the host answers this path with T, as hotseat-proto defines it; the SDK trusts the host it was pointed at.
    return (await response.json()) as T;
  };

  return { json, request };
};
