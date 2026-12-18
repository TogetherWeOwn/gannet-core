// Type-checks the generated index.d.ts the way the website consumes it. Never run.
import {
  ApiError,
  ContractError,
  createClient,
  fixtures,
  parseCatalog,
  parseQuote,
  parseReceipt,
  type Amount,
  type Fetch,
  type Plan,
  type Quote,
  type Receipt,
  type TierId,
} from '@gannet/contract';

function total(receipt: Receipt): Amount {
  switch (receipt.status) {
    case 'held':
      return receipt.held.total;
    case 'pending':
      return receipt.disputed.total;
    case 'settled':
      return receipt.charged.total;
    case 'released':
      return receipt.released.total;
    case 'denied':
      return receipt.required;
    case 'corrected':
      return receipt.refunded.total;
    default: {
      const unreachable: never = receipt;
      return unreachable;
    }
  }
}

const settled = parseReceipt(fixtures['1.1.2-rc.3']['fixtures/settled.json']);
const amount: string = total(settled);
const sequence: number = settled.sequence;
if (settled.status === 'settled') {
  const quantity: number | undefined = settled.lines[0]?.quantity;
  void quantity;
}
// @ts-expect-error money is a string, never a number
const asNumber: number = settled.balance.monthly;
// @ts-expect-error the previous release has no quotes
void fixtures['1.0.0']['quotes/usd20x5.json'];

const plans: ReadonlyArray<Plan> = parseCatalog(fixtures['1.0.0']['catalog.json']).plans ?? [];
const tier: TierId = plans[0]?.id ?? 'usd20';
const quote: Quote = parseQuote(fixtures['1.1.2-rc.3']['quotes/usd20x5.json']);
const day: number = quote.limits.starts.per_day;

declare const fetch: Fetch;
const client = createClient({ baseUrl: 'https://api.example.test', fetch });
export async function render(): Promise<string> {
  try {
    const receipts = await client.listReceipts('req-settled');
    const next = await client.getQuote(tier, 5);
    // @ts-expect-error unknown tier id
    await client.getQuote('usd30', 1);
    return `${receipts.length} ${next.price} ${amount} ${sequence} ${asNumber} ${day}`;
  } catch (error) {
    if (error instanceof ApiError) return `${error.status} ${error.code} ${error.body.message}`;
    if (error instanceof ContractError) return `${error.path} ${error.expected} ${error.status ?? ''}`;
    throw error;
  }
}
