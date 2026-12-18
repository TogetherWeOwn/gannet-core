/** The OpenAPI 3.1 document every decoder checks against. */
export declare const openapi: {
  readonly openapi: string;
  readonly info: { readonly title: string; readonly version: string };
  readonly paths: Readonly<Record<string, unknown>>;
  readonly components: { readonly schemas: Readonly<Record<string, unknown>> };
};

/**
 * A response that does not match the contract. `path` is a JSONPath such as `$.lines[0].quantity`,
 * and `expected` says what the contract wants there. Neither repeats an identifier the response
 * holds: a member name the contract does not define appears as `*`, and an expectation names a
 * position such as `$[0]`, or a value the caller passed in, instead of an account, event or
 * sequence from the response.
 */
export declare class ContractError extends Error {
  readonly name: 'ContractError';
  readonly path: string;
  readonly expected: string;
  /** The HTTP status, when the damaged text came from `createClient`. */
  status?: number;
}

/** A non-2xx response whose body matches `ErrorBody`. */
export declare class ApiError extends Error {
  readonly name: 'ApiError';
  readonly status: number;
  readonly code: string;
  readonly body: ErrorBody;
}

/**
 * Each decoder reads the response text and throws `ContractError` on any damage. Besides what the
 * schema refuses, that is a syntax error, a member named twice in one object, text that is not
 * well-formed Unicode, a number past the range of a double, more than 127 nested arrays and objects,
 * and an integer field written with a fraction, an exponent or as `-0`. Values are what `JSON.parse`
 * returns, unknown members included. Text from `response.text()` has already lost any invalid UTF-8
 * and byte order mark, so decode bytes with `new TextDecoder('utf-8', { fatal: true, ignoreBOM: true })`.
 */
export declare function parseReceipt(text: string): Receipt;
export declare function parseReceipts(text: string): Receipts;
export declare function parseCatalog(text: string): Catalog;
export declare function parseQuote(text: string): Quote;
export declare function parseError(text: string): ErrorBody;

/**
 * The part of `fetch` the client uses. The global `fetch` and SvelteKit's `fetch` both fit. A custom
 * `fetch` must resolve to a `Response`, or an object with `ok`, `status` and `arrayBuffer()`. The
 * client reads the body as bytes, so it can refuse invalid UTF-8 and a byte order mark that `text()`
 * would replace or drop. Without `arrayBuffer()` it throws a `TypeError` and never calls `text()`.
 */
export type Fetch = (
  url: string,
  init: { readonly headers: Readonly<Record<string, string>> },
) => Promise<{ readonly ok: boolean; readonly status: number; arrayBuffer(): Promise<ArrayBuffer> }>;

export type ClientOptions = {
  /** For example `https://api.example.test`. A trailing slash is ignored. */
  readonly baseUrl: string;
  /** Defaults to `globalThis.fetch`. */
  readonly fetch?: Fetch;
};

/**
 * One method per OpenAPI operation. Each resolves to the decoded body or rejects with `ApiError` or
 * `ContractError`. A body that decodes but answers a different request is a `ContractError` too.
 */
export type Client = {
  getCatalog(): Promise<Catalog>;
  /** Resolves only to the quote for exactly this tier and seat count. */
  getQuote(tier: TierId, seats: number): Promise<Quote>;
  /**
   * Resolves to this request's history as a ledger records it: at least one receipt, every one for
   * exactly this request and the account of the first, in ascending `sequence`, no event twice. It
   * opens with the hold or denial whose event is the request, and a denial ends it. A hold goes
   * pending at most once, then settles or releases once, and only a settle takes corrections, each
   * naming that settle. A history read while the request is still open may stop after any receipt.
   *
   * The client cannot know which account you expect, or see a receipt left out where the rest still
   * reads as a history, such as a pending before its settle or the latest correction. Compare
   * `account` with the account you asked for, and the history with records you trust, such as a
   * manifest, before you rely on it being complete.
   *
   * Fetches `/v1/receipts/{request}`, percent-encoded once, or `/v1/receipts?request=.` and
   * `?request=..` for the two keys a URL path cannot carry.
   */
  listReceipts(request: RequestKey): Promise<Receipts>;
};

export declare function createClient(options: ClientOptions): Client;

