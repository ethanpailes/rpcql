import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import * as planner from "../../../../../node/rpcqlmysql/index.mjs";
import { RpcError, RpcServer, type RpcContext, type RpcResult } from "./rpc.ts";
import {
  InventoryClient,
  InventorySort,
  type CatalogOverview,
  type GetVehicleRow,
  type InventoryFilter,
  type NewMake,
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

export interface UpdateVehicleRequest {
  readonly vehicleId: string;
  readonly patch: VehiclePatch;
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

function handleSearchInventory(
  _context: RpcContext,
  pool: PoolLike,
  filter: InventoryFilter,
): Promise<SearchInventoryRow[]> {
  return new InventoryClient(pool, planner).searchInventory(filter);
}

function handleGetCatalogOverview(
  _context: RpcContext,
  pool: PoolLike,
  locationId: number | null,
): Promise<CatalogOverview> {
  return new InventoryClient(pool, planner).catalogOverview(locationId);
}

function handleGetPriceRankedInventory(
  _context: RpcContext,
  pool: PoolLike,
  locationId: number | null,
): Promise<PriceRankedInventoryRow[]> {
  return new InventoryClient(pool, planner).priceRankedInventory(locationId);
}

async function handleGetVehicle(
  _context: RpcContext,
  pool: PoolLike,
  vehicleId: string,
): Promise<GetVehicleRow> {
  const vehicle = await new InventoryClient(pool, planner).getVehicle(vehicleId);
  if (vehicle === null) {
    throw new RpcError("NOT_FOUND", `vehicle ${vehicleId} not found`);
  }
  return vehicle;
}

async function handleGetLocation(
  _context: RpcContext,
  pool: PoolLike,
  locationId: number,
): Promise<RequireLocationRow> {
  try {
    return await new ShowroomClient(pool, planner).requireLocation(locationId);
  } catch (error) {
    if (isMissingRowError(error)) {
      throw new RpcError("NOT_FOUND", `location ${locationId} not found`, {
        cause: error,
      });
    }
    throw error;
  }
}

function handleListLocations(
  _context: RpcContext,
  pool: PoolLike,
  _request: void,
): Promise<ListLocationsRow[]> {
  return new ShowroomClient(pool, planner).listLocations();
}

async function handleUpdateVehicle(
  _context: RpcContext,
  pool: PoolLike,
  request: UpdateVehicleRequest,
): Promise<number> {
  const updatedCount = await new InventoryClient(pool, planner).updateVehicle(
    request.vehicleId,
    request.patch,
  );
  if (updatedCount === 0) {
    throw new RpcError("NOT_FOUND", `vehicle ${request.vehicleId} not found`);
  }
  return updatedCount;
}

function handleImportMakes(
  _context: RpcContext,
  pool: PoolLike,
  makes: readonly NewMake[],
): Promise<number> {
  return new InventoryClient(pool, planner).importMakes(makes);
}

async function handleBookTestDrive(
  _context: RpcContext,
  pool: PoolLike,
  request: BookTestDriveRequest,
): Promise<BookTestDriveResponse> {
  if (!request.customerName.trim() || !request.customerEmail.trim()) {
    throw new RpcError("INVALID_ARGUMENT", "customerName and customerEmail are required");
  }
  return withTransaction(pool, async (client) => {
    const [lockRows] = await client.query(
      "SELECT 1 FROM vehicles WHERE id = ? AND status = 'available' FOR UPDATE",
      [request.vehicleId],
    );
    if ((lockRows as readonly unknown[]).length === 0) {
      throw new RpcError("FAILED_PRECONDITION", `vehicle ${request.vehicleId} is not available`);
    }
    const showroomClient = new ShowroomClient(client, planner);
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

async function handleCancelTestDrive(
  _context: RpcContext,
  pool: PoolLike,
  testDriveId: string,
): Promise<number> {
  const deletedCount = await new ShowroomClient(pool, planner).deleteTestDrive(testDriveId);
  if (deletedCount === 0) {
    throw new RpcError("NOT_FOUND", `test drive ${testDriveId} not found`);
  }
  return deletedCount;
}

async function handleRecordSale(
  _context: RpcContext,
  pool: PoolLike,
  request: RecordSaleRequest,
): Promise<RecordSaleResponse> {
  if (!request.buyerName.trim() || !request.buyerEmail.trim()) {
    throw new RpcError("INVALID_ARGUMENT", "buyerName and buyerEmail are required");
  }
  return withTransaction(pool, async (client) => {
    const soldCount = await new InventoryClient(client, planner).markVehicleSold(request.vehicleId);
    if (soldCount === 0) {
      throw new RpcError("FAILED_PRECONDITION", `vehicle ${request.vehicleId} is not available`);
    }
    const showroomClient = new ShowroomClient(client, planner);
    const cancelledTestDrives = await showroomClient.cancelScheduledTestDrives(request.vehicleId);
    await showroomClient.upsertCustomer(randomUUID(), request.buyerName, request.buyerEmail, null);
    const customer = await showroomClient.getCustomerByEmail(request.buyerEmail);
    if (customer === null) {
      throw new Error("getCustomerByEmail returned no row");
    }
    const saleId = randomUUID();
    await new SalesClient(client, planner).recordSale(
      saleId,
      request.vehicleId,
      customer.id,
      request.salespersonId,
      request.salePriceCents,
    );
    return { saleId, customerId: customer.id, cancelledTestDrives };
  });
}

async function handleGetSalesDashboard(
  _context: RpcContext,
  pool: PoolLike,
  request: GetSalesDashboardRequest,
): Promise<GetSalesDashboardResponse> {
  const salesClient = new SalesClient(pool, planner);
  const [leaderboard, recentSales] = await Promise.all([
    salesClient.salespersonLeaderboard(request.locationId, request.activeOnly, request.sort),
    salesClient.recentSales(request.recentLimit),
  ]);
  return { leaderboard, recentSales };
}

export function createServer(pool: PoolLike): RpcServer<PoolLike> {
  const server = new RpcServer(pool);
  server.handle("SearchInventory", handleSearchInventory);
  server.handle("GetCatalogOverview", handleGetCatalogOverview);
  server.handle("GetPriceRankedInventory", handleGetPriceRankedInventory);
  server.handle("GetVehicle", handleGetVehicle);
  server.handle("GetLocation", handleGetLocation);
  server.handle("ListLocations", handleListLocations);
  server.handle("UpdateVehicle", handleUpdateVehicle);
  server.handle("ImportMakes", handleImportMakes);
  server.handle("BookTestDrive", handleBookTestDrive);
  server.handle("CancelTestDrive", handleCancelTestDrive);
  server.handle("RecordSale", handleRecordSale);
  server.handle("GetSalesDashboard", handleGetSalesDashboard);
  return server;
}

function formatDollars(cents: number): string {
  const whole = Math.trunc(cents / 100);
  const fraction = Math.abs(cents % 100)
    .toString()
    .padStart(2, "0");
  return `$${whole}.${fraction}`;
}

export async function runDemo(server: RpcServer<PoolLike>): Promise<void> {
  let requestCounter = 0;
  let currentRequestId = "";

  function nextContext(): RpcContext {
    requestCounter += 1;
    currentRequestId = `req-${String(requestCounter).padStart(2, "0")}`;
    return { requestId: currentRequestId };
  }

  function logResult<Response>(
    method: string,
    result: RpcResult<Response>,
    summarize: (response: Response) => string,
  ): void {
    if (result.ok) {
      console.log(`[${currentRequestId}] ${method} -> OK: ${summarize(result.response)}`);
    } else {
      console.log(`[${currentRequestId}] ${method} -> ${result.code}: ${result.message}`);
    }
  }

  const camryId = "00000000-0000-4000-8000-000000000101";
  const civicId = "00000000-0000-4000-8000-000000000103";
  const rivianId = "00000000-0000-4000-8000-000000000105";
  const missingVehicleId = "00000000-0000-4000-8000-000000000999";

  logResult(
    "SearchInventory",
    await server.call<InventoryFilter, SearchInventoryRow[]>(nextContext(), "SearchInventory", {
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
    }),
    (vehicles) => {
      const top = vehicles[0];
      const topLabel = top ? `${top.year} ${top.make} ${top.model}` : "none";
      return `${vehicles.length} available (top: ${topLabel})`;
    },
  );

  logResult(
    "GetCatalogOverview",
    await server.call<number | null, CatalogOverview>(nextContext(), "GetCatalogOverview", null),
    (overview) => {
      const pick = overview.featured_pick;
      const pickLabel = pick
        ? `${pick.year} ${pick.make} ${pick.model} @ ${formatDollars(pick.price_cents)}`
        : "none";
      return `${overview.makes.length} makes, ${overview.body_styles.length} body styles, featured=${pickLabel}`;
    },
  );

  logResult(
    "GetPriceRankedInventory",
    await server.call<number | null, PriceRankedInventoryRow[]>(
      nextContext(),
      "GetPriceRankedInventory",
      null,
    ),
    (entries) =>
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

  logResult(
    "GetVehicle",
    await server.call<string, GetVehicleRow>(nextContext(), "GetVehicle", camryId),
    (vehicle) =>
      `${vehicle.year} ${vehicle.make} ${vehicle.model} ${formatDollars(vehicle.price_cents)} [${vehicle.status}]`,
  );

  logResult(
    "GetVehicle",
    await server.call<string, GetVehicleRow>(nextContext(), "GetVehicle", missingVehicleId),
    (vehicle) => vehicle.id,
  );

  logResult(
    "ListLocations",
    await server.call<void, ListLocationsRow[]>(nextContext(), "ListLocations", undefined),
    (locations) =>
      locations.map((location) => `${location.name} (${location.available_vehicles})`).join(", "),
  );

  logResult(
    "GetLocation",
    await server.call<number, RequireLocationRow>(nextContext(), "GetLocation", 1),
    (location) => `${location.name} — ${location.city}, ${location.state}`,
  );

  logResult(
    "GetLocation",
    await server.call<number, RequireLocationRow>(nextContext(), "GetLocation", 999),
    (location) => location.name,
  );

  logResult(
    "UpdateVehicle",
    await server.call<UpdateVehicleRequest, number>(nextContext(), "UpdateVehicle", {
      vehicleId: civicId,
      patch: {
        price_cents: { Set: 2140000 },
        mileage: "Keep" as const,
        featured: "Keep" as const,
        notes: { Set: "Price reduced for weekend event." },
      },
    }),
    (updatedCount) => `${civicId} updated=${updatedCount}`,
  );

  logResult(
    "ImportMakes",
    await server.call<readonly NewMake[], number>(nextContext(), "ImportMakes", [
      { id: 100, name: "Lucid", country: "USA" },
      { id: 101, name: "Toyota", country: "Japan" },
    ]),
    (insertedCount) => `inserted=${insertedCount}`,
  );

  const booked = await server.call<BookTestDriveRequest, BookTestDriveResponse>(
    nextContext(),
    "BookTestDrive",
    {
      vehicleId: camryId,
      customerName: "Taylor Morgan",
      customerEmail: "taylor@example.com",
      customerPhone: "503-555-0177",
      salespersonId: 1,
      scheduledFor: "2026-03-10T14:00:00Z",
    },
  );
  logResult(
    "BookTestDrive",
    booked,
    ({ testDriveId, customerId }) => `testDriveId=${testDriveId} customerId=${customerId}`,
  );

  if (booked.ok) {
    logResult(
      "CancelTestDrive",
      await server.call<string, number>(
        nextContext(),
        "CancelTestDrive",
        booked.response.testDriveId,
      ),
      (deletedCount) => `deleted=${deletedCount}`,
    );
  }

  logResult(
    "RecordSale",
    await server.call<RecordSaleRequest, RecordSaleResponse>(nextContext(), "RecordSale", {
      vehicleId: rivianId,
      buyerName: "Casey Nguyen",
      buyerEmail: "casey@example.com",
      salespersonId: 2,
      salePriceCents: 7850000,
    }),
    ({ saleId, cancelledTestDrives }) =>
      `saleId=${saleId} cancelledTestDrives=${cancelledTestDrives}`,
  );

  logResult(
    "RecordSale",
    await server.call<RecordSaleRequest, RecordSaleResponse>(nextContext(), "RecordSale", {
      vehicleId: rivianId,
      buyerName: "Repeat Buyer",
      buyerEmail: "repeat@example.com",
      salespersonId: 2,
      salePriceCents: 7850000,
    }),
    ({ saleId }) => saleId,
  );

  logResult(
    "GetSalesDashboard",
    await server.call<GetSalesDashboardRequest, GetSalesDashboardResponse>(
      nextContext(),
      "GetSalesDashboard",
      {
        locationId: null,
        activeOnly: true,
        sort: LeaderboardSort.RevenueDesc,
        recentLimit: 5,
      },
    ),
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
    await runDemo(createServer(pool));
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
