import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { invokeRpc, RpcError, type RpcContext, type RpcResult } from "./rpc.ts";
import {
  InventoryClient,
  InventorySort,
  type CatalogOverview,
  type GetVehicleRow,
  type InventoryFilter,
  type NewMake,
  type Planner,
  type PriceRankedInventoryRow,
  type Queryable,
  type SearchInventoryRow,
  type VehiclePatch,
} from "./rpcql/inventory.ts";
import {
  LeaderboardSort,
  SalesClient,
  type RecentSalesRow,
  type SalespersonLeaderboardRow,
} from "./rpcql/sales.ts";
import {
  ShowroomClient,
  type ListLocationsRow,
  type RequireLocationRow,
} from "./rpcql/showroom.ts";

export interface PoolClientLike extends Queryable {
  beginTransaction(): Promise<void>;
  commit(): Promise<void>;
  rollback(): Promise<void>;
  release(): void;
}

export interface PoolLike extends Queryable {
  getConnection(): Promise<PoolClientLike>;
}

const BASE_DIR = resolve(dirname(fileURLToPath(import.meta.url)), "..");

export interface SearchInventoryRequest {
  readonly filter: InventoryFilter;
}

export interface SearchInventoryResponse {
  readonly vehicles: readonly SearchInventoryRow[];
}

export interface GetCatalogOverviewRequest {
  readonly locationId: number | null;
}

export interface GetCatalogOverviewResponse {
  readonly overview: CatalogOverview;
}

export interface GetPriceRankedInventoryRequest {
  readonly locationId: number | null;
}

export interface GetPriceRankedInventoryResponse {
  readonly entries: readonly PriceRankedInventoryRow[];
}

export interface GetVehicleRequest {
  readonly vehicleId: string;
}

export interface GetVehicleResponse {
  readonly vehicle: GetVehicleRow;
}

export interface GetLocationRequest {
  readonly locationId: number;
}

export interface GetLocationResponse {
  readonly location: RequireLocationRow;
}

export type ListLocationsRequest = Record<string, never>;

export interface ListLocationsResponse {
  readonly locations: readonly ListLocationsRow[];
}

export interface UpdateVehicleRequest {
  readonly vehicleId: string;
  readonly patch: VehiclePatch;
}

export interface UpdateVehicleResponse {
  readonly updatedCount: number;
}

export interface ImportMakesRequest {
  readonly makes: readonly NewMake[];
}

export interface ImportMakesResponse {
  readonly insertedCount: number;
}

export interface BookTestDriveRequest {
  readonly vehicleId: string;
  readonly customerName: string;
  readonly customerEmail: string;
  readonly customerPhone: string | null;
  readonly salespersonId: number | null;
  readonly scheduledFor: string;
}

export interface BookTestDriveResponse {
  readonly testDriveId: string;
  readonly customerId: string;
}

export interface CancelTestDriveRequest {
  readonly testDriveId: string;
}

export interface CancelTestDriveResponse {
  readonly deletedCount: number;
}

export interface RecordSaleRequest {
  readonly vehicleId: string;
  readonly buyerName: string;
  readonly buyerEmail: string;
  readonly salespersonId: number;
  readonly salePriceCents: number;
}

export interface RecordSaleResponse {
  readonly saleId: string;
  readonly customerId: string;
  readonly cancelledTestDrives: number;
}

export interface GetSalesDashboardRequest {
  readonly locationId: number | null;
  readonly activeOnly: boolean;
  readonly sort: LeaderboardSort;
  readonly recentLimit: number;
}

export interface GetSalesDashboardResponse {
  readonly leaderboard: readonly SalespersonLeaderboardRow[];
  readonly recentSales: readonly RecentSalesRow[];
}

function isMissingRowError(error: unknown): boolean {
  const message = error instanceof Error ? error.message : String(error);
  return (
    message.includes("`one()` expected exactly 1 row, got 0") ||
    message.includes("returned no row")
  );
}

async function withTransaction<Result>(
  pool: PoolLike,
  operation: (client: PoolClientLike) => Promise<Result>,
): Promise<Result> {
  const client = await pool.getConnection();
  try {
    await client.beginTransaction();
    const result = await operation(client);
    await client.commit();
    return result;
  } catch (error) {
    await client.rollback();
    throw error;
  } finally {
    client.release();
  }
}

export class DealershipService {
  readonly #pool: PoolLike;
  readonly #planner: Planner;

  constructor(pool: PoolLike, planner: Planner) {
    this.#pool = pool;
    this.#planner = planner;
  }

  async searchInventory(
    _context: RpcContext,
    request: SearchInventoryRequest,
  ): Promise<SearchInventoryResponse> {
    const vehicles = await new InventoryClient(this.#pool, this.#planner).searchInventory(
      request.filter,
    );
    return { vehicles };
  }

  async getCatalogOverview(
    _context: RpcContext,
    request: GetCatalogOverviewRequest,
  ): Promise<GetCatalogOverviewResponse> {
    const overview = await new InventoryClient(this.#pool, this.#planner).catalogOverview(
      request.locationId,
    );
    return { overview };
  }

  async getPriceRankedInventory(
    _context: RpcContext,
    request: GetPriceRankedInventoryRequest,
  ): Promise<GetPriceRankedInventoryResponse> {
    const entries = await new InventoryClient(this.#pool, this.#planner).priceRankedInventory(
      request.locationId,
    );
    return { entries };
  }

  async getVehicle(_context: RpcContext, request: GetVehicleRequest): Promise<GetVehicleResponse> {
    const vehicle = await new InventoryClient(this.#pool, this.#planner).getVehicle(
      request.vehicleId,
    );
    if (vehicle === null) {
      throw new RpcError("NOT_FOUND", `vehicle ${request.vehicleId} not found`);
    }
    return { vehicle };
  }

  async getLocation(
    _context: RpcContext,
    request: GetLocationRequest,
  ): Promise<GetLocationResponse> {
    try {
      const location = await new ShowroomClient(this.#pool, this.#planner).requireLocation(
        request.locationId,
      );
      return { location };
    } catch (error) {
      if (isMissingRowError(error)) {
        throw new RpcError("NOT_FOUND", `location ${request.locationId} not found`, {
          cause: error,
        });
      }
      throw error;
    }
  }

  async listLocations(
    _context: RpcContext,
    _request: ListLocationsRequest,
  ): Promise<ListLocationsResponse> {
    const locations = await new ShowroomClient(this.#pool, this.#planner).listLocations();
    return { locations };
  }

  async updateVehicle(
    _context: RpcContext,
    request: UpdateVehicleRequest,
  ): Promise<UpdateVehicleResponse> {
    const updatedCount = await new InventoryClient(this.#pool, this.#planner).updateVehicle(
      request.vehicleId,
      request.patch,
    );
    if (updatedCount === 0) {
      throw new RpcError("NOT_FOUND", `vehicle ${request.vehicleId} not found`);
    }
    return { updatedCount };
  }

  async importMakes(
    _context: RpcContext,
    request: ImportMakesRequest,
  ): Promise<ImportMakesResponse> {
    const insertedCount = await new InventoryClient(this.#pool, this.#planner).importMakes(
      request.makes,
    );
    return { insertedCount };
  }

  async bookTestDrive(
    _context: RpcContext,
    request: BookTestDriveRequest,
  ): Promise<BookTestDriveResponse> {
    if (!request.customerName.trim() || !request.customerEmail.trim()) {
      throw new RpcError("INVALID_ARGUMENT", "customerName and customerEmail are required");
    }
    return withTransaction(this.#pool, async (client) => {
      const [lockRows] = await client.query(
        "SELECT 1 FROM vehicles WHERE id = ? AND status = 'available' FOR UPDATE",
        [request.vehicleId],
      );
      if ((lockRows as readonly unknown[]).length === 0) {
        throw new RpcError("FAILED_PRECONDITION", `vehicle ${request.vehicleId} is not available`);
      }
      const showroomClient = new ShowroomClient(client, this.#planner);
      await showroomClient.upsertCustomer(
        randomUUID(),
        request.customerName,
        request.customerEmail,
        request.customerPhone,
      );
      const customer = await showroomClient.getCustomerByEmail(request.customerEmail);
      if (customer === null) {
        throw new Error("getCustomerByEmail returned no row");
      }
      const testDriveId = randomUUID();
      await showroomClient.insertTestDrive(
        testDriveId,
        request.vehicleId,
        customer.id,
        request.salespersonId,
        request.scheduledFor,
      );
      return { testDriveId, customerId: customer.id };
    });
  }

  async cancelTestDrive(
    _context: RpcContext,
    request: CancelTestDriveRequest,
  ): Promise<CancelTestDriveResponse> {
    const deletedCount = await new ShowroomClient(this.#pool, this.#planner).deleteTestDrive(
      request.testDriveId,
    );
    if (deletedCount === 0) {
      throw new RpcError("NOT_FOUND", `test drive ${request.testDriveId} not found`);
    }
    return { deletedCount };
  }

  async recordSale(_context: RpcContext, request: RecordSaleRequest): Promise<RecordSaleResponse> {
    if (!request.buyerName.trim() || !request.buyerEmail.trim()) {
      throw new RpcError("INVALID_ARGUMENT", "buyerName and buyerEmail are required");
    }
    return withTransaction(this.#pool, async (client) => {
      const soldCount = await new InventoryClient(client, this.#planner).markVehicleSold(
        request.vehicleId,
      );
      if (soldCount === 0) {
        throw new RpcError("FAILED_PRECONDITION", `vehicle ${request.vehicleId} is not available`);
      }
      const showroomClient = new ShowroomClient(client, this.#planner);
      const cancelledTestDrives = await showroomClient.cancelScheduledTestDrives(request.vehicleId);
      await showroomClient.upsertCustomer(
        randomUUID(),
        request.buyerName,
        request.buyerEmail,
        null,
      );
      const customer = await showroomClient.getCustomerByEmail(request.buyerEmail);
      if (customer === null) {
        throw new Error("getCustomerByEmail returned no row");
      }
      const saleId = randomUUID();
      await new SalesClient(client, this.#planner).recordSale(
        saleId,
        request.vehicleId,
        customer.id,
        request.salespersonId,
        request.salePriceCents,
      );
      return { saleId, customerId: customer.id, cancelledTestDrives };
    });
  }

  async getSalesDashboard(
    _context: RpcContext,
    request: GetSalesDashboardRequest,
  ): Promise<GetSalesDashboardResponse> {
    const salesClient = new SalesClient(this.#pool, this.#planner);
    const [leaderboard, recentSales] = await Promise.all([
      salesClient.salespersonLeaderboard(request.locationId, request.activeOnly, request.sort),
      salesClient.recentSales(request.recentLimit),
    ]);
    return { leaderboard, recentSales };
  }
}

function formatDollars(cents: number): string {
  const whole = Math.trunc(cents / 100);
  const fraction = Math.abs(cents % 100)
    .toString()
    .padStart(2, "0");
  return `$${whole}.${fraction}`;
}

export async function runDemo(service: DealershipService): Promise<void> {
  let requestCounter = 0;

  async function callRpc<Request, Response>(
    method: string,
    request: Request,
    handler: (context: RpcContext, request: Request) => Response | Promise<Response>,
    summarize: (response: Response) => string,
  ): Promise<RpcResult<Response>> {
    requestCounter += 1;
    const requestId = `req-${String(requestCounter).padStart(2, "0")}`;
    const result = await invokeRpc(method, { requestId }, request, handler);
    if (result.code === "OK") {
      console.log(`[${requestId}] ${method} -> OK: ${summarize(result.response)}`);
    } else {
      console.log(`[${requestId}] ${method} -> ${result.code}: ${result.message}`);
    }
    return result;
  }

  const camryId = "00000000-0000-4000-8000-000000000101";
  const civicId = "00000000-0000-4000-8000-000000000103";
  const rivianId = "00000000-0000-4000-8000-000000000105";
  const missingVehicleId = "00000000-0000-4000-8000-000000000999";

  await callRpc(
    "DealershipService/searchInventory",
    {
      filter: {
        makes: [],
        body_styles: [],
        conditions: [],
        fuel_types: [],
        location_id: null,
        min_year: null,
        max_year: null,
        min_price_cents: null,
        max_price_cents: null,
        max_mileage: null,
        include_unavailable: false,
        sort: InventorySort.FeaturedFirst,
        limit: null,
        offset: 0,
      },
    },
    (context, request) => service.searchInventory(context, request),
    ({ vehicles }) => {
      const top = vehicles[0];
      const topLabel = top ? `${top.year} ${top.make} ${top.model}` : "none";
      return `${vehicles.length} available (top: ${topLabel})`;
    },
  );

  await callRpc(
    "DealershipService/getCatalogOverview",
    { locationId: null },
    (context, request) => service.getCatalogOverview(context, request),
    ({ overview }) => {
      const pick = overview.featured_pick;
      const pickLabel = pick
        ? `${pick.year} ${pick.make} ${pick.model} @ ${formatDollars(pick.price_cents)}`
        : "none";
      return `${overview.makes.length} makes, ${overview.body_styles.length} body styles, featured=${pickLabel}`;
    },
  );

  await callRpc(
    "DealershipService/getPriceRankedInventory",
    { locationId: null },
    (context, request) => service.getPriceRankedInventory(context, request),
    ({ entries }) =>
      entries
        .map((entry) => {
          const previous =
            entry.prev_price_cents === null ? "n/a" : formatDollars(entry.prev_price_cents);
          const running =
            entry.running_make_total_cents === null
              ? "n/a"
              : formatDollars(entry.running_make_total_cents);
          return `${entry.make}#${entry.rank_in_make} ${entry.model} ${formatDollars(entry.price_cents)} (prev=${previous}, sum=${running})`;
        })
        .join("; "),
  );

  await callRpc(
    "DealershipService/getVehicle",
    { vehicleId: camryId },
    (context, request) => service.getVehicle(context, request),
    ({ vehicle }) =>
      `${vehicle.year} ${vehicle.make} ${vehicle.model} ${formatDollars(vehicle.price_cents)} [${vehicle.status}]`,
  );

  await callRpc(
    "DealershipService/getVehicle",
    { vehicleId: missingVehicleId },
    (context, request) => service.getVehicle(context, request),
    ({ vehicle }) => vehicle.id,
  );

  await callRpc(
    "DealershipService/listLocations",
    {},
    (context, request) => service.listLocations(context, request),
    ({ locations }) =>
      locations.map((location) => `${location.name} (${location.available_vehicles})`).join(", "),
  );

  await callRpc(
    "DealershipService/getLocation",
    { locationId: 1 },
    (context, request) => service.getLocation(context, request),
    ({ location }) => `${location.name} — ${location.city}, ${location.state}`,
  );

  await callRpc(
    "DealershipService/getLocation",
    { locationId: 999 },
    (context, request) => service.getLocation(context, request),
    ({ location }) => location.name,
  );

  await callRpc(
    "DealershipService/updateVehicle",
    {
      vehicleId: civicId,
      patch: {
        price_cents: { Set: 2140000 },
        mileage: "Keep" as const,
        featured: "Keep" as const,
        notes: { Set: "Price reduced for weekend event." },
      },
    },
    (context, request) => service.updateVehicle(context, request),
    ({ updatedCount }) => `${civicId} updated=${updatedCount}`,
  );

  await callRpc(
    "DealershipService/importMakes",
    {
      makes: [
        { id: 100, name: "Lucid", country: "USA" },
        { id: 101, name: "Toyota", country: "Japan" },
      ],
    },
    (context, request) => service.importMakes(context, request),
    ({ insertedCount }) => `inserted=${insertedCount}`,
  );

  const booked = await callRpc(
    "DealershipService/bookTestDrive",
    {
      vehicleId: camryId,
      customerName: "Taylor Morgan",
      customerEmail: "taylor@example.com",
      customerPhone: "503-555-0177",
      salespersonId: 1,
      scheduledFor: "2026-03-10T14:00:00Z",
    },
    (context, request) => service.bookTestDrive(context, request),
    ({ testDriveId, customerId }) => `testDriveId=${testDriveId} customerId=${customerId}`,
  );

  if (booked.code === "OK") {
    await callRpc(
      "DealershipService/cancelTestDrive",
      { testDriveId: booked.response.testDriveId },
      (context, request) => service.cancelTestDrive(context, request),
      ({ deletedCount }) => `deleted=${deletedCount}`,
    );
  }

  await callRpc(
    "DealershipService/recordSale",
    {
      vehicleId: rivianId,
      buyerName: "Casey Nguyen",
      buyerEmail: "casey@example.com",
      salespersonId: 2,
      salePriceCents: 7850000,
    },
    (context, request) => service.recordSale(context, request),
    ({ saleId, cancelledTestDrives }) =>
      `saleId=${saleId} cancelledTestDrives=${cancelledTestDrives}`,
  );

  await callRpc(
    "DealershipService/recordSale",
    {
      vehicleId: rivianId,
      buyerName: "Repeat Buyer",
      buyerEmail: "repeat@example.com",
      salespersonId: 2,
      salePriceCents: 7850000,
    },
    (context, request) => service.recordSale(context, request),
    ({ saleId }) => saleId,
  );

  await callRpc(
    "DealershipService/getSalesDashboard",
    {
      locationId: null,
      activeOnly: true,
      sort: LeaderboardSort.RevenueDesc,
      recentLimit: 5,
    },
    (context, request) => service.getSalesDashboard(context, request),
    ({ leaderboard, recentSales }) => {
      const leader = leaderboard[0];
      const leaderLabel = leader
        ? `${leader.full_name} (${leader.deals_closed} deals, ${formatDollars(leader.total_revenue_cents ?? 0)})`
        : "none";
      return `${leaderboard.length} active reps (leader: ${leaderLabel}), ${recentSales.length} recent sales`;
    },
  );
}

async function main(): Promise<void> {
  const mysql = await import("mysql2/promise");
  const planner: Planner = await import("../../../../../node/rpcqlmysql/index.mjs");
  const setup = process.argv.includes("--setup");
  const databaseUrl =
    process.env["DATABASE_URL"] || "mysql://root@127.0.0.1:3306/car_dealership";

  const pool = mysql.createPool({ uri: databaseUrl, multipleStatements: setup });
  try {
    if (setup) {
      await pool.query(readFileSync(resolve(BASE_DIR, "schema.sql"), "utf8"));
      await pool.query(readFileSync(resolve(BASE_DIR, "seed.sql"), "utf8"));
    }
    await new InventoryClient(pool, planner).verifySchema();
    await new ShowroomClient(pool, planner).verifySchema();
    await new SalesClient(pool, planner).verifySchema();
    await runDemo(new DealershipService(pool, planner));
  } finally {
    await pool.end();
  }
}

const isMain =
  process.argv[1] !== undefined && resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  main().catch((error: unknown) => {
    console.error(error);
    process.exitCode = 1;
  });
}
