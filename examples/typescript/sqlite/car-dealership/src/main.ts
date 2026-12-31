import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { open, type Database } from "../../../../../node/rpcqlsqlite/index.mjs";
import { RpcError, RpcServer, type RpcContext, type RpcResult } from "./rpc.ts";
import {
  InventoryClient,
  InventorySort,
  type CatalogOverview,
  type GetVehicleRow,
  type InventoryFilter,
  type NewMake,
  type PriceRankedInventoryRow,
  type SearchInventoryRow,
  type UpdateVehicleRow,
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

function handleSearchInventory(
  _context: RpcContext,
  database: Database,
  filter: InventoryFilter,
): SearchInventoryRow[] {
  return new InventoryClient(database).searchInventory(filter);
}

function handleGetCatalogOverview(
  _context: RpcContext,
  database: Database,
  locationId: number | null,
): CatalogOverview {
  return new InventoryClient(database).catalogOverview(locationId);
}

function handleGetPriceRankedInventory(
  _context: RpcContext,
  database: Database,
  locationId: number | null,
): PriceRankedInventoryRow[] {
  return new InventoryClient(database).priceRankedInventory(locationId);
}

function handleGetVehicle(
  _context: RpcContext,
  database: Database,
  vehicleId: string,
): GetVehicleRow {
  const vehicle = new InventoryClient(database).getVehicle(vehicleId);
  if (vehicle === null) {
    throw new RpcError("NOT_FOUND", `vehicle ${vehicleId} not found`);
  }
  return vehicle;
}

function handleGetLocation(
  _context: RpcContext,
  database: Database,
  locationId: number,
): RequireLocationRow {
  try {
    return new ShowroomClient(database).requireLocation(locationId);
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
  database: Database,
  _request: void,
): ListLocationsRow[] {
  return new ShowroomClient(database).listLocations();
}

function handleUpdateVehicle(
  _context: RpcContext,
  database: Database,
  request: UpdateVehicleRequest,
): UpdateVehicleRow {
  const [vehicle] = new InventoryClient(database).updateVehicle(request.vehicleId, request.patch);
  if (!vehicle) {
    throw new RpcError("NOT_FOUND", `vehicle ${request.vehicleId} not found`);
  }
  return vehicle;
}

function handleImportMakes(
  _context: RpcContext,
  database: Database,
  makes: readonly NewMake[],
): number {
  return new InventoryClient(database).importMakes(makes);
}

function handleBookTestDrive(
  _context: RpcContext,
  database: Database,
  request: BookTestDriveRequest,
): BookTestDriveResponse {
  if (!request.customerName.trim() || !request.customerEmail.trim()) {
    throw new RpcError("INVALID_ARGUMENT", "customerName and customerEmail are required");
  }
  return database.transaction((transaction) => {
    const vehicle = new InventoryClient(transaction).getVehicle(request.vehicleId);
    if (vehicle === null) {
      throw new RpcError("NOT_FOUND", `vehicle ${request.vehicleId} not found`);
    }
    if (vehicle.status !== "available") {
      throw new RpcError("FAILED_PRECONDITION", `vehicle ${request.vehicleId} is not available`);
    }
    const showroomClient = new ShowroomClient(transaction);
    const [customer] = showroomClient.upsertCustomer(
      randomUUID(),
      request.customerName,
      request.customerEmail,
      request.customerPhone,
    );
    if (!customer) {
      throw new Error("upsertCustomer returned no row");
    }
    const testDriveId = randomUUID();
    showroomClient.insertTestDrive(
      testDriveId,
      request.vehicleId,
      customer.id,
      request.salespersonId,
      request.scheduledFor,
    );
    return { testDriveId, customerId: customer.id };
  });
}

function handleCancelTestDrive(
  _context: RpcContext,
  database: Database,
  testDriveId: string,
): number {
  const deletedCount = new ShowroomClient(database).deleteTestDrive(testDriveId);
  if (deletedCount === 0) {
    throw new RpcError("NOT_FOUND", `test drive ${testDriveId} not found`);
  }
  return deletedCount;
}

function handleRecordSale(
  _context: RpcContext,
  database: Database,
  request: RecordSaleRequest,
): RecordSaleResponse {
  if (!request.buyerName.trim() || !request.buyerEmail.trim()) {
    throw new RpcError("INVALID_ARGUMENT", "buyerName and buyerEmail are required");
  }
  return database.transaction((transaction) => {
    const soldCount = new InventoryClient(transaction).markVehicleSold(request.vehicleId);
    if (soldCount === 0) {
      throw new RpcError("FAILED_PRECONDITION", `vehicle ${request.vehicleId} is not available`);
    }
    const showroomClient = new ShowroomClient(transaction);
    const cancelledTestDrives = showroomClient.cancelScheduledTestDrives(request.vehicleId);
    const [customer] = showroomClient.upsertCustomer(
      randomUUID(),
      request.buyerName,
      request.buyerEmail,
      null,
    );
    if (!customer) {
      throw new Error("upsertCustomer returned no row");
    }
    const [sale] = new SalesClient(transaction).recordSale(
      randomUUID(),
      request.vehicleId,
      customer.id,
      request.salespersonId,
      request.salePriceCents,
    );
    if (!sale) {
      throw new Error("recordSale returned no row");
    }
    return { saleId: sale.id, customerId: customer.id, cancelledTestDrives };
  });
}

function handleGetSalesDashboard(
  _context: RpcContext,
  database: Database,
  request: GetSalesDashboardRequest,
): GetSalesDashboardResponse {
  const salesClient = new SalesClient(database);
  const leaderboard = salesClient.salespersonLeaderboard(
    request.locationId,
    request.activeOnly,
    request.sort,
  );
  const recentSales = salesClient.recentSales(request.recentLimit);
  return { leaderboard, recentSales };
}

export function createServer(database: Database): RpcServer<Database> {
  const server = new RpcServer(database);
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

export async function runDemo(server: RpcServer<Database>): Promise<void> {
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
    await server.call<UpdateVehicleRequest, UpdateVehicleRow>(nextContext(), "UpdateVehicle", {
      vehicleId: civicId,
      patch: {
        price_cents: { Set: 2140000 },
        mileage: "Keep" as const,
        featured: "Keep" as const,
        notes: { Set: "Price reduced for weekend event." },
      },
    }),
    (vehicle) =>
      `${vehicle.id} price=${formatDollars(vehicle.price_cents)} notes=${JSON.stringify(vehicle.notes)}`,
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
  const setupFlag = process.argv.includes("--setup");
  const envPath = process.env["DATABASE_PATH"] ?? "";
  const dbPath = envPath || ":memory:";
  const shouldSetup = setupFlag || !envPath;

  const database = open(dbPath);
  try {
    database.execBatch("PRAGMA foreign_keys = ON;");
    if (shouldSetup) {
      database.execBatch(readFileSync(resolve(BASE_DIR, "schema.sql"), "utf8"));
      database.execBatch(readFileSync(resolve(BASE_DIR, "seed.sql"), "utf8"));
    }
    await runDemo(createServer(database));
  } finally {
    database.close();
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
