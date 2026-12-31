import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import http, { type IncomingMessage, type Server, type ServerResponse } from "node:http";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import {
  InventoryClient,
  InventorySort,
  type InventoryFilter,
  type NewMake,
  type Patch,
  type Planner,
  type Queryable,
} from "./rpcql/inventory.ts";
import { LeaderboardSort, SalesClient } from "./rpcql/sales.ts";
import { ShowroomClient } from "./rpcql/showroom.ts";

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
const FUELS = ["gasoline", "hybrid", "electric", "diesel"] as const;

const PAGE_STYLE =
  "body { font-family: system-ui, sans-serif; max-width: 960px; margin: 1.5rem auto; " +
  "padding: 0 1rem; line-height: 1.4; }" +
  "nav { margin-bottom: 1.5rem; border-bottom: 1px solid #ccc; padding-bottom: 0.5rem; }" +
  "nav a { margin-right: 1rem; }" +
  "table { border-collapse: collapse; width: 100%; margin: 1rem 0; }" +
  "th, td { border: 1px solid #ddd; padding: 0.4rem 0.6rem; text-align: left; }" +
  "form.inline > * { margin-right: 0.5rem; margin-bottom: 0.5rem; }" +
  "fieldset { margin: 1rem 0; }" +
  "label { display: inline-block; margin-right: 0.75rem; margin-bottom: 0.4rem; }";

function formatDollars(cents: number): string {
  const whole = Math.trunc(cents / 100);
  const frac = Math.abs(cents % 100)
    .toString()
    .padStart(2, "0");
  return `$${whole}.${frac}`;
}

function escapeHtml(text: string): string {
  return text
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

function renderPage(title: string, body: string): string {
  return (
    `<!doctype html><html><head><meta charset="utf-8">` +
    `<title>${escapeHtml(title)} — Car Dealership</title>` +
    `<style>${PAGE_STYLE}</style></head><body>` +
    `<nav><a href="/">Inventory</a><a href="/staff">Staff Dashboard</a></nav>` +
    `${body}</body></html>`
  );
}

function parseOptionalInt(raw: string): number | null {
  const trimmed = raw.trim();
  if (!trimmed || !/^-?\d+$/.test(trimmed)) {
    return null;
  }
  const value = Number.parseInt(trimmed, 10);
  return Number.isSafeInteger(value) ? value : null;
}

async function readForm(req: IncomingMessage): Promise<URLSearchParams> {
  const chunks: Uint8Array[] = [];
  for await (const chunk of req) {
    chunks.push(typeof chunk === "string" ? Buffer.from(chunk) : chunk);
  }
  return new URLSearchParams(Buffer.concat(chunks).toString("utf8"));
}

function sendHtml(res: ServerResponse, status: number, htmlBody: string): void {
  const payload = Buffer.from(htmlBody, "utf8");
  res.writeHead(status, {
    "Content-Type": "text/html; charset=utf-8",
    "Content-Length": payload.length,
  });
  res.end(payload);
}

function sendText(res: ServerResponse, status: number, message: string): void {
  const payload = Buffer.from(message, "utf8");
  res.writeHead(status, {
    "Content-Type": "text/plain; charset=utf-8",
    "Content-Length": payload.length,
  });
  res.end(payload);
}

function sendRedirect(res: ServerResponse, location: string): void {
  res.writeHead(303, { Location: location, "Content-Length": 0 });
  res.end();
}

async function withTransaction<T>(
  pool: PoolLike,
  fn: (client: PoolClientLike) => Promise<T>,
): Promise<T> {
  const client = await pool.getConnection();
  try {
    await client.beginTransaction();
    const result = await fn(client);
    await client.commit();
    return result;
  } catch (err) {
    await client.rollback();
    throw err;
  } finally {
    client.release();
  }
}

async function handleIndex(
  res: ServerResponse,
  pool: PoolLike,
  planner: Planner,
  query: URLSearchParams,
): Promise<void> {
  const selectedMake = query.get("make") ?? "";
  const selectedStyle = query.get("body_style") ?? "";
  const selectedFuel = query.get("fuel") ?? "";
  const maxPriceStr = query.get("max_price") ?? "";
  const selectedLocation = query.get("location_id") ?? "";
  const rawSort = query.get("sort") ?? "featured";

  let sortKey = "featured";
  let sortOrder: InventorySort = InventorySort.FeaturedFirst;
  if (rawSort === "price_asc") {
    sortKey = "price_asc";
    sortOrder = InventorySort.PriceAsc;
  } else if (rawSort === "price_desc") {
    sortKey = "price_desc";
    sortOrder = InventorySort.PriceDesc;
  } else if (rawSort === "year_desc") {
    sortKey = "year_desc";
    sortOrder = InventorySort.YearDesc;
  } else if (rawSort === "mileage_asc") {
    sortKey = "mileage_asc";
    sortOrder = InventorySort.MileageAsc;
  }

  const maxPriceDollars = parseOptionalInt(maxPriceStr);
  const filter: InventoryFilter = {
    makes: selectedMake ? [selectedMake] : [],
    body_styles: selectedStyle ? [selectedStyle] : [],
    conditions: [],
    fuel_types: selectedFuel ? [selectedFuel] : [],
    location_id: parseOptionalInt(selectedLocation),
    min_year: null,
    max_year: null,
    min_price_cents: null,
    max_price_cents: maxPriceDollars !== null ? maxPriceDollars * 100 : null,
    max_mileage: null,
    include_unavailable: false,
    sort: sortOrder,
    limit: null,
    offset: 0,
  };

  const inventoryClient = new InventoryClient(pool, planner);
  const [vehicles, makes, styles, locations] = await Promise.all([
    inventoryClient.searchInventory(filter),
    inventoryClient.countsByMake(null),
    inventoryClient.countsByBodyStyle(),
    new ShowroomClient(pool, planner).listLocations(),
  ]);

  const makeOptions = makes
    .map(
      (item) =>
        `<option value="${escapeHtml(item.make)}"${item.make === selectedMake ? " selected" : ""}>${escapeHtml(item.make)} (${item.vehicle_count})</option>`,
    )
    .join("");
  const styleOptions = styles
    .map(
      (item) =>
        `<option value="${escapeHtml(item.body_style)}"${item.body_style === selectedStyle ? " selected" : ""}>${escapeHtml(item.body_style)} (${item.vehicle_count})</option>`,
    )
    .join("");
  const fuelOptions = FUELS.map(
    (fuel) => `<option value="${fuel}"${fuel === selectedFuel ? " selected" : ""}>${fuel}</option>`,
  ).join("");
  const locationOptions = locations
    .map(
      (loc) =>
        `<option value="${loc.id}"${String(loc.id) === selectedLocation ? " selected" : ""}>${escapeHtml(loc.name)} (${loc.available_vehicles})</option>`,
    )
    .join("");
  const sortOptions = (
    [
      ["featured", "Featured"],
      ["price_asc", "Price: low to high"],
      ["price_desc", "Price: high to low"],
      ["year_desc", "Newest"],
      ["mileage_asc", "Lowest mileage"],
    ] as const
  )
    .map(
      ([value, label]) =>
        `<option value="${value}"${value === sortKey ? " selected" : ""}>${label}</option>`,
    )
    .join("");

  const vehicleRows =
    vehicles.length === 0
      ? `<tr><td colspan="7">No matching vehicles.</td></tr>`
      : vehicles
          .map(
            (vehicle) =>
              `<tr><td><a href="/vehicles/${escapeHtml(vehicle.id)}">${vehicle.year} ${escapeHtml(vehicle.make)} ${escapeHtml(vehicle.model)}</a>${vehicle.featured ? " ★" : ""}</td>` +
              `<td>${escapeHtml(vehicle.body_style)}</td><td>${escapeHtml(vehicle.fuel)}</td>` +
              `<td>${escapeHtml(vehicle.condition)}</td><td>${vehicle.mileage}</td>` +
              `<td>${formatDollars(vehicle.price_cents)}</td><td>${escapeHtml(vehicle.location_name)}</td></tr>`,
          )
          .join("");

  const locationItems = locations
    .map(
      (loc) =>
        `<li>${escapeHtml(loc.name)} — ${escapeHtml(loc.city)}, ${escapeHtml(loc.state)} (${escapeHtml(loc.phone)}): ${loc.available_vehicles} available</li>`,
    )
    .join("");

  const body =
    `<h1>Inventory</h1><form class="inline" method="get" action="/">` +
    `<select name="make"><option value="">All makes</option>${makeOptions}</select>` +
    `<select name="body_style"><option value="">All body styles</option>${styleOptions}</select>` +
    `<select name="fuel"><option value="">All fuels</option>${fuelOptions}</select>` +
    `<input type="number" name="max_price" placeholder="Max price ($)" value="${escapeHtml(maxPriceStr)}" min="0">` +
    `<select name="location_id"><option value="">All locations</option>${locationOptions}</select>` +
    `<select name="sort">${sortOptions}</select>` +
    `<button type="submit">Filter</button><a href="/">Reset</a></form>` +
    `<table><tr><th>Vehicle</th><th>Style</th><th>Fuel</th><th>Condition</th><th>Mileage</th><th>Price</th><th>Location</th></tr>${vehicleRows}</table>` +
    `<h2>Locations</h2><ul>${locationItems}</ul>`;
  sendHtml(res, 200, renderPage("Inventory", body));
}

async function handleVehicle(
  res: ServerResponse,
  pool: PoolLike,
  planner: Planner,
  vehicleId: string,
): Promise<void> {
  const vehicle = (await new InventoryClient(pool, planner).getVehicle(vehicleId))[0];
  if (!vehicle) {
    sendText(res, 404, "not found");
    return;
  }
  const escapedId = escapeHtml(vehicle.id);
  const title = `${vehicle.year} ${vehicle.make} ${vehicle.model}`;
  const notesText = vehicle.notes !== null ? escapeHtml(vehicle.notes) : "None";
  const actionsHtml =
    vehicle.status === "available"
      ? `<fieldset><legend>Book a Test Drive</legend>` +
        `<form method="post" action="/vehicles/${escapedId}/test-drives">` +
        `<label>Name: <input type="text" name="name" required></label>` +
        `<label>Email: <input type="email" name="email" required></label>` +
        `<label>Phone: <input type="text" name="phone"></label>` +
        `<label>When (ISO): <input type="text" name="scheduled_for" value="2026-03-01T14:00:00Z" required></label>` +
        `<button type="submit">Schedule</button></form></fieldset>` +
        `<fieldset><legend>Record Sale</legend>` +
        `<form method="post" action="/vehicles/${escapedId}/sell">` +
        `<label>Buyer Name: <input type="text" name="name" required></label>` +
        `<label>Buyer Email: <input type="email" name="email" required></label>` +
        `<label>Salesperson ID: <input type="number" name="salesperson_id" value="1" required></label>` +
        `<label>Sale Price ($): <input type="number" name="sale_price" value="${Math.trunc(vehicle.price_cents / 100)}" required></label>` +
        `<button type="submit">Complete Sale</button></form></fieldset>`
      : "";

  const body =
    `<h1>${escapeHtml(title)}</h1>` +
    `<p><strong>Status:</strong> ${escapeHtml(vehicle.status)} | <strong>Price:</strong> ${formatDollars(vehicle.price_cents)} | <strong>Mileage:</strong> ${vehicle.mileage} mi</p>` +
    `<p><strong>VIN:</strong> ${escapeHtml(vehicle.vin)} | <strong>Color:</strong> ${escapeHtml(vehicle.color)} | <strong>Condition:</strong> ${escapeHtml(vehicle.condition)} | <strong>Fuel:</strong> ${escapeHtml(vehicle.fuel)} | <strong>Style:</strong> ${escapeHtml(vehicle.body_style)}</p>` +
    `<p><strong>Notes:</strong> ${notesText}</p>` +
    `<p><strong>Location:</strong> ${escapeHtml(vehicle.location_name)}, ${escapeHtml(vehicle.location_city)}, ${escapeHtml(vehicle.location_state)} (${escapeHtml(vehicle.location_phone)})</p>` +
    `<fieldset><legend>Update Listing</legend>` +
    `<form method="post" action="/vehicles/${escapedId}/patch">` +
    `<label>Price ($): <input type="number" name="price" placeholder="leave blank to keep"></label>` +
    `<label>Notes: <input type="text" name="notes" placeholder="leave blank to keep"></label>` +
    `<label><input type="checkbox" name="clear_notes" value="1"> Clear notes</label>` +
    `<button type="submit">Save</button></form></fieldset>` +
    actionsHtml;
  sendHtml(res, 200, renderPage(title, body));
}

async function handlePatch(
  res: ServerResponse,
  pool: PoolLike,
  planner: Planner,
  vehicleId: string,
  form: URLSearchParams,
): Promise<void> {
  const priceRaw = (form.get("price") ?? "").trim();
  let pricePatch: Patch<number> = "Keep";
  if (priceRaw) {
    const dollars = parseOptionalInt(priceRaw);
    if (dollars === null) {
      sendText(res, 400, "invalid price");
      return;
    }
    pricePatch = { Set: dollars * 100 };
  }

  const notesRaw = (form.get("notes") ?? "").trim();
  let notesPatch: Patch<string | null> = "Keep";
  if (form.get("clear_notes") === "1") {
    notesPatch = { Set: null };
  } else if (notesRaw) {
    notesPatch = { Set: notesRaw };
  }

  await new InventoryClient(pool, planner).updateVehicle(vehicleId, {
    price_cents: pricePatch,
    mileage: "Keep",
    featured: "Keep",
    notes: notesPatch,
  });
  sendRedirect(res, `/vehicles/${vehicleId}`);
}

async function handleBookTestDrive(
  res: ServerResponse,
  pool: PoolLike,
  planner: Planner,
  vehicleId: string,
  form: URLSearchParams,
): Promise<void> {
  const rawPhone = (form.get("phone") ?? "").trim();
  const phone = rawPhone || null;

  const booked = await withTransaction(pool, async (client) => {
    const [lockRows] = await client.query(
      "SELECT 1 FROM vehicles WHERE id = ? AND status = 'available' FOR UPDATE",
      [vehicleId],
    );
    if ((lockRows as readonly unknown[]).length === 0) {
      return false;
    }
    const email = form.get("email") ?? "";
    const showroomClient = new ShowroomClient(client, planner);
    await showroomClient.upsertCustomer(
      randomUUID(),
      form.get("name") ?? "",
      email,
      phone,
    );
    const [existingCustomer] = await showroomClient.getCustomerByEmail(email);
    if (!existingCustomer) {
      throw new Error("getCustomerByEmail returned no row");
    }
    await showroomClient.insertTestDrive(
      randomUUID(),
      vehicleId,
      existingCustomer.id,
      null,
      form.get("scheduled_for") ?? "",
    );
    return true;
  });

  if (!booked) {
    sendText(res, 409, "vehicle is not available");
    return;
  }
  sendRedirect(res, "/staff");
}

async function handleSell(
  res: ServerResponse,
  pool: PoolLike,
  planner: Planner,
  vehicleId: string,
  form: URLSearchParams,
): Promise<void> {
  const salespersonId = parseOptionalInt(form.get("salesperson_id") ?? "");
  if (salespersonId === null) {
    sendText(res, 400, "invalid salesperson_id");
    return;
  }
  const saleDollars = parseOptionalInt(form.get("sale_price") ?? "");
  if (saleDollars === null) {
    sendText(res, 400, "invalid sale_price");
    return;
  }

  const sold = await withTransaction(pool, async (client) => {
    const updated = await new InventoryClient(client, planner).markVehicleSold(vehicleId);
    if (updated === 0) {
      return false;
    }
    const email = form.get("email") ?? "";
    const showroomClient = new ShowroomClient(client, planner);
    await showroomClient.upsertCustomer(
      randomUUID(),
      form.get("name") ?? "",
      email,
      null,
    );
    const [existingCustomer] = await showroomClient.getCustomerByEmail(email);
    if (!existingCustomer) {
      throw new Error("getCustomerByEmail returned no row");
    }
    await new SalesClient(client, planner).recordSale(
      randomUUID(),
      vehicleId,
      existingCustomer.id,
      salespersonId,
      saleDollars * 100,
    );
    await showroomClient.cancelScheduledTestDrives(vehicleId);
    return true;
  });

  if (!sold) {
    sendText(res, 409, "vehicle is not available");
    return;
  }
  sendRedirect(res, "/staff");
}

async function handleDeleteTestDrive(
  res: ServerResponse,
  pool: PoolLike,
  planner: Planner,
  testDriveId: string,
): Promise<void> {
  await new ShowroomClient(pool, planner).deleteTestDrive(testDriveId);
  sendRedirect(res, "/staff");
}

async function handleImportMakes(
  res: ServerResponse,
  pool: PoolLike,
  planner: Planner,
  form: URLSearchParams,
): Promise<void> {
  const rawRows = form.get("rows") ?? "";
  const makes: NewMake[] = [];
  for (const line of rawRows.split(/\r?\n/)) {
    const trimmedLine = line.trim();
    if (!trimmedLine) {
      continue;
    }
    const fields = trimmedLine.split(",");
    if (fields.length !== 3) {
      sendText(res, 400, `invalid make row: ${trimmedLine}`);
      return;
    }
    const makeId = parseOptionalInt(fields[0]!);
    const makeName = fields[1]!.trim();
    const country = fields[2]!.trim();
    if (makeId === null || !makeName || !country) {
      sendText(res, 400, `invalid make row: ${trimmedLine}`);
      return;
    }
    makes.push({ id: makeId, name: makeName, country });
  }
  await new InventoryClient(pool, planner).importMakes(makes);
  sendRedirect(res, "/staff");
}

async function handleStaff(
  res: ServerResponse,
  pool: PoolLike,
  planner: Planner,
  query: URLSearchParams,
): Promise<void> {
  const showAll = query.get("all") === "1";
  const rawSort = query.get("sort") ?? "revenue";
  const sortKey = rawSort === "deals" || rawSort === "name" ? rawSort : "revenue";
  const sortOrder =
    sortKey === "deals"
      ? LeaderboardSort.DealsDesc
      : sortKey === "name"
        ? LeaderboardSort.NameAsc
        : LeaderboardSort.RevenueDesc;

  const salesClient = new SalesClient(pool, planner);
  const [drives, board, recent] = await Promise.all([
    new ShowroomClient(pool, planner).listTestDrives(null, "scheduled"),
    salesClient.salespersonLeaderboard(null, !showAll, sortOrder),
    salesClient.recentSales(10),
  ]);

  const driveRows =
    drives.length === 0
      ? `<tr><td colspan="6">No scheduled test drives.</td></tr>`
      : drives
          .map(
            (drive) =>
              `<tr><td>${escapeHtml(drive.scheduled_for)}</td>` +
              `<td><a href="/vehicles/${escapeHtml(drive.vehicle_id)}">${drive.vehicle_year} ${escapeHtml(drive.make)} ${escapeHtml(drive.model)}</a></td>` +
              `<td>${escapeHtml(drive.customer_name)} (${escapeHtml(drive.customer_email)})</td>` +
              `<td>${escapeHtml(drive.location_name)}</td>` +
              `<td>${escapeHtml(drive.salesperson_name ?? "unassigned")}</td>` +
              `<td><form method="post" action="/test-drives/${escapeHtml(drive.id)}/delete"><button type="submit">Delete</button></form></td></tr>`,
          )
          .join("");

  const toggleLink = showAll
    ? `<a href="/staff?sort=${sortKey}">Active only</a>`
    : `<a href="/staff?sort=${sortKey}&amp;all=1">Include inactive</a>`;
  const boardRows = board
    .map(
      (entry) =>
        `<tr><td>${escapeHtml(entry.full_name)}</td><td>${escapeHtml(entry.location_name)}</td>` +
        `<td>${entry.deals_closed}</td><td>${entry.total_revenue_cents !== null ? formatDollars(entry.total_revenue_cents) : "$0.00"}</td></tr>`,
    )
    .join("");
  const saleRows =
    recent.length === 0
      ? `<tr><td colspan="5">No sales yet.</td></tr>`
      : recent
          .map(
            (sale) =>
              `<tr><td>${escapeHtml(sale.sold_at)}</td>` +
              `<td>${sale.year} ${escapeHtml(sale.make)} ${escapeHtml(sale.model)}</td>` +
              `<td>${escapeHtml(sale.customer_name)}</td><td>${escapeHtml(sale.salesperson_name)}</td>` +
              `<td>${formatDollars(sale.sale_price_cents)}</td></tr>`,
          )
          .join("");

  const body =
    `<h1>Staff Dashboard</h1><h2>Scheduled Test Drives</h2>` +
    `<table><tr><th>When</th><th>Vehicle</th><th>Customer</th><th>Location</th><th>Salesperson</th><th>Action</th></tr>${driveRows}</table>` +
    `<h2>Salesperson Leaderboard</h2>` +
    `<p>Sort: <a href="/staff?sort=revenue">Revenue</a> | <a href="/staff?sort=deals">Deals</a> | <a href="/staff?sort=name">Name</a> | ${toggleLink}</p>` +
    `<table><tr><th>Name</th><th>Location</th><th>Deals</th><th>Revenue</th></tr>${boardRows}</table>` +
    `<h2>Recent Sales</h2>` +
    `<table><tr><th>Sold At</th><th>Vehicle</th><th>Buyer</th><th>Salesperson</th><th>Price</th></tr>${saleRows}</table>` +
    `<h2>Import Makes</h2>` +
    `<form method="post" action="/makes/import"><textarea name="rows" rows="3" cols="32" placeholder="100,Rivian,USA&#10;101,Lucid,USA"></textarea><br><button type="submit">Import</button></form>`;
  sendHtml(res, 200, renderPage("Staff Dashboard", body));
}

export function createServer(pool: PoolLike, planner: Planner): Server {
  return http.createServer(async (req, res) => {
    try {
      const url = new URL(req.url ?? "/", "http://localhost");
      const path = url.pathname;
      if (req.method === "GET") {
        if (path === "/") {
          await handleIndex(res, pool, planner, url.searchParams);
        } else if (path === "/staff") {
          await handleStaff(res, pool, planner, url.searchParams);
        } else if (path.startsWith("/vehicles/")) {
          const vehicleId = decodeURIComponent(path.slice("/vehicles/".length));
          if (!vehicleId || vehicleId.includes("/")) {
            sendText(res, 404, "not found");
          } else {
            await handleVehicle(res, pool, planner, vehicleId);
          }
        } else {
          sendText(res, 404, "not found");
        }
      } else if (req.method === "POST") {
        const form = await readForm(req);
        const parts = path.split("/").filter((part) => part.length > 0);
        if (parts.length === 3 && parts[0] === "vehicles") {
          const vehicleId = decodeURIComponent(parts[1]!);
          const action = parts[2];
          if (action === "patch") {
            await handlePatch(res, pool, planner, vehicleId, form);
          } else if (action === "test-drives") {
            await handleBookTestDrive(res, pool, planner, vehicleId, form);
          } else if (action === "sell") {
            await handleSell(res, pool, planner, vehicleId, form);
          } else {
            sendText(res, 404, "not found");
          }
        } else if (parts.length === 3 && parts[0] === "test-drives" && parts[2] === "delete") {
          await handleDeleteTestDrive(res, pool, planner, decodeURIComponent(parts[1]!));
        } else if (parts.length === 2 && parts[0] === "makes" && parts[1] === "import") {
          await handleImportMakes(res, pool, planner, form);
        } else {
          sendText(res, 404, "not found");
        }
      } else {
        sendText(res, 405, "method not allowed");
      }
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      sendText(res, 500, message);
    }
  });
}

function parseAddr(rawAddr: string): [string, number] {
  const colon = rawAddr.lastIndexOf(":");
  return [rawAddr.slice(0, colon), Number.parseInt(rawAddr.slice(colon + 1), 10)];
}

async function main(): Promise<void> {
  const mysql = await import("mysql2/promise");
  const planner: Planner = await import("../../../../../node/rpcqlmysql/index.mjs");
  const setup = process.argv.includes("--setup");
  const databaseUrl =
    process.env["DATABASE_URL"] || "mysql://root@127.0.0.1:3306/car_dealership";

  const pool = mysql.createPool({ uri: databaseUrl, multipleStatements: setup });
  if (setup) {
    await pool.query(readFileSync(resolve(BASE_DIR, "schema.sql"), "utf8"));
    await pool.query(readFileSync(resolve(BASE_DIR, "seed.sql"), "utf8"));
  }
  await new InventoryClient(pool, planner).verifySchema();
  await new ShowroomClient(pool, planner).verifySchema();
  await new SalesClient(pool, planner).verifySchema();

  const rawAddr = process.env["ADDR"] || "127.0.0.1:8080";
  const [host, port] = parseAddr(rawAddr);
  const server = createServer(pool, planner);
  const shutdown = (): void => {
    server.close(() => {
      void pool.end().finally(() => process.exit(0));
    });
  };
  process.on("SIGINT", shutdown);
  process.on("SIGTERM", shutdown);

  server.listen(port, host, () => {
    console.log(`Listening on http://${rawAddr}`);
  });
}

const isMain =
  process.argv[1] !== undefined && resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  void main();
}
