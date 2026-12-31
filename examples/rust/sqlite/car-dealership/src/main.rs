mod http;
mod rpcql;

use http::{Request, Response, escape_html, read_request, write_response};
use rpcql::inventory::{
    InventoryClient, InventoryFilter, InventorySort, NewMake, Patch, VehiclePatch,
};
use rpcql::sales::{LeaderboardSort, SalesClient};
use rpcql::showroom::ShowroomClient;
use std::env;
use std::fmt::Write;
use std::net::TcpListener;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const SCHEMA_SQL: &str = include_str!("../schema.sql");
const SEED_SQL: &str = include_str!("../seed.sql");

static ID_COUNTER: AtomicU64 = AtomicU64::new(1);

fn new_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|dur| dur.as_nanos())
        .unwrap_or(0);
    let seq = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("id-{nanos:x}-{seq}")
}

fn format_dollars(cents: i64) -> String {
    format!("${}.{:02}", cents / 100, (cents % 100).abs())
}

fn page(title: &str, body: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{} — Car Dealership</title>\
<style>\
body {{ font-family: system-ui, sans-serif; max-width: 960px; margin: 1.5rem auto; padding: 0 1rem; line-height: 1.4; }}\
nav {{ margin-bottom: 1.5rem; border-bottom: 1px solid #ccc; padding-bottom: 0.5rem; }}\
nav a {{ margin-right: 1rem; }}\
table {{ border-collapse: collapse; width: 100%; margin: 1rem 0; }}\
th, td {{ border: 1px solid #ddd; padding: 0.4rem 0.6rem; text-align: left; }}\
form.inline > * {{ margin-right: 0.5rem; margin-bottom: 0.5rem; }}\
fieldset {{ margin: 1rem 0; }}\
label {{ display: inline-block; margin-right: 0.75rem; margin-bottom: 0.4rem; }}\
</style></head><body>\
<nav><a href=\"/\">Inventory</a><a href=\"/staff\">Staff Dashboard</a></nav>\
{body}</body></html>",
        escape_html(title)
    )
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let setup_flag = env::args().any(|arg| arg == "--setup");
    let (mut conn, should_setup) = match env::var("DATABASE_PATH") {
        Ok(path) if !path.is_empty() => (rusqlite::Connection::open(&path)?, setup_flag),
        _ => (rusqlite::Connection::open_in_memory()?, true),
    };
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    if should_setup {
        conn.execute_batch(SCHEMA_SQL)?;
        conn.execute_batch(SEED_SQL)?;
    }

    let addr = env::var("ADDR").unwrap_or_else(|_| "127.0.0.1:8080".to_string());
    let listener = TcpListener::bind(&addr)?;
    println!("Listening on http://{addr}");

    for incoming in listener.incoming() {
        let mut stream = match incoming {
            Ok(sock) => sock,
            Err(err) => {
                eprintln!("accept error: {err}");
                continue;
            }
        };
        let req = match read_request(&stream) {
            Ok(Some(req)) => req,
            Ok(None) => continue,
            Err(err) => {
                eprintln!("read error: {err}");
                continue;
            }
        };
        let resp = route(&mut conn, &req)
            .unwrap_or_else(|err| Response::text(500, "Internal Server Error", err));
        if let Err(err) = write_response(&mut stream, &resp) {
            eprintln!("write error: {err}");
        }
    }
    Ok(())
}

fn route(conn: &mut rusqlite::Connection, req: &Request) -> Result<Response, String> {
    let segments: Vec<&str> = req
        .path
        .trim_matches('/')
        .split('/')
        .filter(|seg| !seg.is_empty())
        .collect();

    match (req.method.as_str(), segments.as_slice()) {
        ("GET", []) => handle_index(conn, req),
        ("GET", ["staff"]) => handle_staff(conn, req),
        ("GET", ["vehicles", id]) => handle_vehicle(conn, id),
        ("POST", ["vehicles", id, "patch"]) => handle_patch(conn, id, req),
        ("POST", ["vehicles", id, "test-drives"]) => handle_book_test_drive(conn, id, req),
        ("POST", ["vehicles", id, "sell"]) => handle_sell(conn, id, req),
        ("POST", ["test-drives", id, "delete"]) => handle_delete_test_drive(conn, id),
        ("POST", ["makes", "import"]) => handle_import_makes(conn, req),
        _ => Ok(Response::text(404, "Not Found", "not found")),
    }
}

fn handle_index(conn: &rusqlite::Connection, req: &Request) -> Result<Response, String> {
    let selected_make = req.query.get("make").map(String::as_str).unwrap_or("");
    let selected_style = req.query.get("body_style").map(String::as_str).unwrap_or("");
    let selected_fuel = req.query.get("fuel").map(String::as_str).unwrap_or("");
    let selected_max = req.query.get("max_price").map(String::as_str).unwrap_or("");
    let selected_loc = req.query.get("location_id").map(String::as_str).unwrap_or("");
    let sort_key = req.query.get("sort").map(String::as_str).unwrap_or("featured");

    let sort = match sort_key {
        "price_asc" => InventorySort::PriceAsc,
        "price_desc" => InventorySort::PriceDesc,
        "year_desc" => InventorySort::YearDesc,
        "mileage_asc" => InventorySort::MileageAsc,
        _ => InventorySort::FeaturedFirst,
    };
    let filter = InventoryFilter {
        makes: (!selected_make.is_empty())
            .then(|| vec![selected_make.to_string()])
            .unwrap_or_default(),
        body_styles: (!selected_style.is_empty())
            .then(|| vec![selected_style.to_string()])
            .unwrap_or_default(),
        conditions: Vec::new(),
        fuel_types: (!selected_fuel.is_empty())
            .then(|| vec![selected_fuel.to_string()])
            .unwrap_or_default(),
        location_id: selected_loc.parse::<i64>().ok(),
        min_year: None,
        max_year: None,
        min_price_cents: None,
        max_price_cents: selected_max.parse::<i64>().ok().map(|dollars| dollars * 100),
        max_mileage: None,
        include_unavailable: false,
        sort,
        limit: None,
        offset: 0,
    };

    let inv_client = InventoryClient::new(conn).map_err(|err| err.to_string())?;
    let vehicles = inv_client.search_inventory(filter).map_err(|err| err.to_string())?;
    let makes = inv_client.counts_by_make(None).map_err(|err| err.to_string())?;
    let styles = inv_client.counts_by_body_style().map_err(|err| err.to_string())?;
    let locations = ShowroomClient::new(conn)
        .map_err(|err| err.to_string())?
        .list_locations()
        .map_err(|err| err.to_string())?;

    let mut body = String::from("<h1>Inventory</h1><form class=\"inline\" method=\"get\" action=\"/\">");
    body.push_str("<select name=\"make\"><option value=\"\">All makes</option>");
    for entry in &makes {
        let sel = if selected_make == entry.make { " selected" } else { "" };
        let _ = write!(
            body,
            "<option value=\"{}\"{sel}>{} ({})</option>",
            escape_html(&entry.make),
            escape_html(&entry.make),
            entry.vehicle_count
        );
    }
    body.push_str("</select><select name=\"body_style\"><option value=\"\">All body styles</option>");
    for entry in &styles {
        let sel = if selected_style == entry.body_style { " selected" } else { "" };
        let _ = write!(
            body,
            "<option value=\"{}\"{sel}>{} ({})</option>",
            escape_html(&entry.body_style),
            escape_html(&entry.body_style),
            entry.vehicle_count
        );
    }
    body.push_str("</select><select name=\"fuel\"><option value=\"\">All fuels</option>");
    for fuel in ["gasoline", "hybrid", "electric", "diesel"] {
        let sel = if selected_fuel == fuel { " selected" } else { "" };
        let _ = write!(body, "<option value=\"{fuel}\"{sel}>{fuel}</option>");
    }
    let _ = write!(
        body,
        "</select><input type=\"number\" name=\"max_price\" placeholder=\"Max price ($)\" value=\"{}\" min=\"0\">",
        escape_html(selected_max)
    );
    body.push_str("<select name=\"location_id\"><option value=\"\">All locations</option>");
    for loc in &locations {
        let sel = if selected_loc == loc.id.to_string() { " selected" } else { "" };
        let _ = write!(
            body,
            "<option value=\"{}\"{sel}>{} ({})</option>",
            loc.id,
            escape_html(&loc.name),
            loc.available_vehicles
        );
    }
    body.push_str("</select><select name=\"sort\">");
    for (value, label) in [
        ("featured", "Featured"),
        ("price_asc", "Price: low to high"),
        ("price_desc", "Price: high to low"),
        ("year_desc", "Newest"),
        ("mileage_asc", "Lowest mileage"),
    ] {
        let sel = if sort_key == value { " selected" } else { "" };
        let _ = write!(body, "<option value=\"{value}\"{sel}>{label}</option>");
    }
    body.push_str("</select><button type=\"submit\">Filter</button><a href=\"/\">Reset</a></form>");

    body.push_str("<table><tr><th>Vehicle</th><th>Style</th><th>Fuel</th><th>Condition</th><th>Mileage</th><th>Price</th><th>Location</th></tr>");
    if vehicles.is_empty() {
        body.push_str("<tr><td colspan=\"7\">No matching vehicles.</td></tr>");
    }
    for vehicle in &vehicles {
        let star = if vehicle.featured { " ★" } else { "" };
        let _ = write!(
            body,
            "<tr><td><a href=\"/vehicles/{}\">{} {} {}</a>{star}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            escape_html(&vehicle.id),
            vehicle.year,
            escape_html(&vehicle.make),
            escape_html(&vehicle.model),
            escape_html(&vehicle.body_style),
            escape_html(&vehicle.fuel),
            escape_html(&vehicle.condition),
            vehicle.mileage,
            format_dollars(vehicle.price_cents),
            escape_html(&vehicle.location_name),
        );
    }
    body.push_str("</table><h2>Locations</h2><ul>");
    for loc in &locations {
        let _ = write!(
            body,
            "<li>{} — {}, {} ({}): {} available</li>",
            escape_html(&loc.name),
            escape_html(&loc.city),
            escape_html(&loc.state),
            escape_html(&loc.phone),
            loc.available_vehicles
        );
    }
    body.push_str("</ul>");
    Ok(Response::html(page("Inventory", &body)))
}

fn handle_vehicle(conn: &rusqlite::Connection, id: &str) -> Result<Response, String> {
    let mut rows = InventoryClient::new(conn)
        .map_err(|err| err.to_string())?
        .get_vehicle(id.to_string())
        .map_err(|err| err.to_string())?;
    let Some(vehicle) = rows.pop() else {
        return Ok(Response::text(404, "Not Found", "vehicle not found"));
    };

    let title = format!("{} {} {}", vehicle.year, vehicle.make, vehicle.model);
    let eid = escape_html(&vehicle.id);
    let mut body = format!(
        "<h1>{}</h1>\
<p><strong>Status:</strong> {} | <strong>Price:</strong> {} | <strong>Mileage:</strong> {} mi</p>\
<p><strong>VIN:</strong> {} | <strong>Color:</strong> {} | <strong>Condition:</strong> {} | <strong>Fuel:</strong> {} | <strong>Style:</strong> {}</p>\
<p><strong>Notes:</strong> {}</p>\
<p><strong>Location:</strong> {}, {}, {} ({})</p>\
<fieldset><legend>Update Listing</legend>\
<form method=\"post\" action=\"/vehicles/{eid}/patch\">\
<label>Price ($): <input type=\"number\" name=\"price\" placeholder=\"leave blank to keep\"></label>\
<label>Notes: <input type=\"text\" name=\"notes\" placeholder=\"leave blank to keep\"></label>\
<label><input type=\"checkbox\" name=\"clear_notes\" value=\"1\"> Clear notes</label>\
<button type=\"submit\">Save</button></form></fieldset>",
        escape_html(&title),
        escape_html(&vehicle.status),
        format_dollars(vehicle.price_cents),
        vehicle.mileage,
        escape_html(&vehicle.vin),
        escape_html(&vehicle.color),
        escape_html(&vehicle.condition),
        escape_html(&vehicle.fuel),
        escape_html(&vehicle.body_style),
        escape_html(vehicle.notes.as_deref().unwrap_or("None")),
        escape_html(&vehicle.location_name),
        escape_html(&vehicle.location_city),
        escape_html(&vehicle.location_state),
        escape_html(&vehicle.location_phone),
    );

    if vehicle.status == "available" {
        let _ = write!(
            body,
            "<fieldset><legend>Book a Test Drive</legend>\
<form method=\"post\" action=\"/vehicles/{eid}/test-drives\">\
<label>Name: <input type=\"text\" name=\"name\" required></label>\
<label>Email: <input type=\"email\" name=\"email\" required></label>\
<label>Phone: <input type=\"text\" name=\"phone\"></label>\
<label>When (ISO): <input type=\"text\" name=\"scheduled_for\" value=\"2026-03-01T14:00:00Z\" required></label>\
<button type=\"submit\">Schedule</button></form></fieldset>\
<fieldset><legend>Record Sale</legend>\
<form method=\"post\" action=\"/vehicles/{eid}/sell\">\
<label>Buyer Name: <input type=\"text\" name=\"name\" required></label>\
<label>Buyer Email: <input type=\"email\" name=\"email\" required></label>\
<label>Salesperson ID: <input type=\"number\" name=\"salesperson_id\" value=\"1\" required></label>\
<label>Sale Price ($): <input type=\"number\" name=\"sale_price\" value=\"{}\" required></label>\
<button type=\"submit\">Complete Sale</button></form></fieldset>",
            vehicle.price_cents / 100
        );
    }
    Ok(Response::html(page(&title, &body)))
}

fn handle_patch(conn: &rusqlite::Connection, id: &str, req: &Request) -> Result<Response, String> {
    let price_cents = match req.form.get("price").map(|val| val.trim()).filter(|val| !val.is_empty()) {
        Some(raw) => match raw.parse::<i64>() {
            Ok(dollars) => Patch::Set(dollars * 100),
            Err(_) => return Ok(Response::text(400, "Bad Request", "invalid price")),
        },
        None => Patch::Keep,
    };
    let notes = if req.form.get("clear_notes").map(String::as_str) == Some("1") {
        Patch::Set(None)
    } else if let Some(text) = req.form.get("notes").map(|val| val.trim()).filter(|val| !val.is_empty()) {
        Patch::Set(Some(text.to_string()))
    } else {
        Patch::Keep
    };

    let patch = VehiclePatch {
        price_cents,
        mileage: Patch::Keep,
        featured: Patch::Keep,
        notes,
    };
    InventoryClient::new(conn)
        .map_err(|err| err.to_string())?
        .update_vehicle(id.to_string(), patch)
        .map_err(|err| err.to_string())?;
    Ok(Response::redirect(format!("/vehicles/{id}")))
}

fn handle_book_test_drive(
    conn: &mut rusqlite::Connection,
    id: &str,
    req: &Request,
) -> Result<Response, String> {
    let name = req.form.get("name").cloned().unwrap_or_default();
    let email = req.form.get("email").cloned().unwrap_or_default();
    let phone = req
        .form
        .get("phone")
        .map(|val| val.trim().to_string())
        .filter(|val| !val.is_empty());
    let scheduled_for = req.form.get("scheduled_for").cloned().unwrap_or_default();

    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|err| err.to_string())?;
    let available = InventoryClient::new(&tx)
        .map_err(|err| err.to_string())?
        .get_vehicle(id.to_string())
        .map_err(|err| err.to_string())?
        .pop()
        .is_some_and(|vehicle| vehicle.status == "available");
    if !available {
        return Ok(Response::text(409, "Conflict", "vehicle is not available"));
    }

    let showroom_client = ShowroomClient::new(&tx).map_err(|err| err.to_string())?;
    let mut customer_rows = match showroom_client.upsert_customer(new_id(), name, email, phone) {
        Ok(rows) => rows,
        Err(err) => return Ok(Response::text(400, "Bad Request", err.to_string())),
    };
    let customer_id = customer_rows
        .pop()
        .ok_or_else(|| "upsert_customer returned no row".to_string())?
        .id;
    showroom_client
        .insert_test_drive(new_id(), id.to_string(), customer_id, None, scheduled_for)
        .map_err(|err| err.to_string())?;
    tx.commit().map_err(|err| err.to_string())?;
    Ok(Response::redirect("/staff"))
}

fn handle_sell(
    conn: &mut rusqlite::Connection,
    id: &str,
    req: &Request,
) -> Result<Response, String> {
    let name = req.form.get("name").cloned().unwrap_or_default();
    let email = req.form.get("email").cloned().unwrap_or_default();
    let Ok(salesperson_id) = req
        .form
        .get("salesperson_id")
        .map(String::as_str)
        .unwrap_or("")
        .parse::<i64>()
    else {
        return Ok(Response::text(400, "Bad Request", "invalid salesperson_id"));
    };
    let Ok(sale_dollars) = req
        .form
        .get("sale_price")
        .map(String::as_str)
        .unwrap_or("")
        .parse::<i64>()
    else {
        return Ok(Response::text(400, "Bad Request", "invalid sale_price"));
    };

    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|err| err.to_string())?;
    let updated = InventoryClient::new(&tx)
        .map_err(|err| err.to_string())?
        .mark_vehicle_sold(id.to_string())
        .map_err(|err| err.to_string())?;
    if updated == 0 {
        return Ok(Response::text(409, "Conflict", "vehicle is not available"));
    }

    let showroom_client = ShowroomClient::new(&tx).map_err(|err| err.to_string())?;
    let mut customer_rows = match showroom_client.upsert_customer(new_id(), name, email, None) {
        Ok(rows) => rows,
        Err(err) => return Ok(Response::text(400, "Bad Request", err.to_string())),
    };
    let customer_id = customer_rows
        .pop()
        .ok_or_else(|| "upsert_customer returned no row".to_string())?
        .id;
    SalesClient::new(&tx)
        .map_err(|err| err.to_string())?
        .record_sale(
            new_id(),
            id.to_string(),
            customer_id,
            salesperson_id,
            sale_dollars * 100,
        )
        .map_err(|err| err.to_string())?;
    showroom_client
        .cancel_scheduled_test_drives(id.to_string())
        .map_err(|err| err.to_string())?;
    tx.commit().map_err(|err| err.to_string())?;
    Ok(Response::redirect("/staff"))
}

fn handle_delete_test_drive(conn: &rusqlite::Connection, id: &str) -> Result<Response, String> {
    ShowroomClient::new(conn)
        .map_err(|err| err.to_string())?
        .delete_test_drive(id.to_string())
        .map_err(|err| err.to_string())?;
    Ok(Response::redirect("/staff"))
}

fn handle_import_makes(conn: &rusqlite::Connection, req: &Request) -> Result<Response, String> {
    let raw_rows = req.form.get("rows").map(String::as_str).unwrap_or("");
    let mut makes = Vec::new();
    for line in raw_rows.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split(',');
        let (Some(raw_id), Some(raw_name), Some(raw_country), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Ok(Response::text(400, "Bad Request", "invalid make row"));
        };
        let Ok(make_id) = raw_id.trim().parse::<i64>() else {
            return Ok(Response::text(400, "Bad Request", "invalid make id"));
        };
        let name = raw_name.trim();
        let country = raw_country.trim();
        if name.is_empty() || country.is_empty() {
            return Ok(Response::text(400, "Bad Request", "invalid make row"));
        }
        makes.push(NewMake {
            id: make_id,
            name: name.to_string(),
            country: country.to_string(),
        });
    }
    InventoryClient::new(conn)
        .map_err(|err| err.to_string())?
        .import_makes(makes)
        .map_err(|err| err.to_string())?;
    Ok(Response::redirect("/staff"))
}

fn handle_staff(conn: &rusqlite::Connection, req: &Request) -> Result<Response, String> {
    let show_all = req.query.get("all").map(String::as_str) == Some("1");
    let sort_key = req.query.get("sort").map(String::as_str).unwrap_or("revenue");
    let sort = match sort_key {
        "deals" => LeaderboardSort::DealsDesc,
        "name" => LeaderboardSort::NameAsc,
        _ => LeaderboardSort::RevenueDesc,
    };

    let drives = ShowroomClient::new(conn)
        .map_err(|err| err.to_string())?
        .list_test_drives(None, Some("scheduled".to_string()))
        .map_err(|err| err.to_string())?;
    let sales_client = SalesClient::new(conn).map_err(|err| err.to_string())?;
    let board = sales_client
        .salesperson_leaderboard(None, !show_all, sort)
        .map_err(|err| err.to_string())?;
    let recent = sales_client.recent_sales(10).map_err(|err| err.to_string())?;

    let mut body = String::from(
        "<h1>Staff Dashboard</h1><h2>Scheduled Test Drives</h2>\
<table><tr><th>When</th><th>Vehicle</th><th>Customer</th><th>Location</th><th>Salesperson</th><th>Action</th></tr>",
    );
    if drives.is_empty() {
        body.push_str("<tr><td colspan=\"6\">No scheduled test drives.</td></tr>");
    }
    for drive in &drives {
        let _ = write!(
            body,
            "<tr><td>{}</td><td><a href=\"/vehicles/{}\">{} {} {}</a></td><td>{} ({})</td><td>{}</td><td>{}</td><td><form method=\"post\" action=\"/test-drives/{}/delete\"><button type=\"submit\">Delete</button></form></td></tr>",
            escape_html(&drive.scheduled_for),
            escape_html(&drive.vehicle_id),
            drive.vehicle_year,
            escape_html(&drive.make),
            escape_html(&drive.model),
            escape_html(&drive.customer_name),
            escape_html(&drive.customer_email),
            escape_html(&drive.location_name),
            escape_html(drive.salesperson_name.as_deref().unwrap_or("unassigned")),
            escape_html(&drive.id),
        );
    }
    let toggle = if show_all {
        format!("<a href=\"/staff?sort={}\">Active only</a>", escape_html(sort_key))
    } else {
        format!("<a href=\"/staff?sort={}&all=1\">Include inactive</a>", escape_html(sort_key))
    };
    let _ = write!(
        body,
        "</table><h2>Salesperson Leaderboard</h2>\
<p>Sort: <a href=\"/staff?sort=revenue\">Revenue</a> | <a href=\"/staff?sort=deals\">Deals</a> | <a href=\"/staff?sort=name\">Name</a> | {toggle}</p>\
<table><tr><th>Name</th><th>Location</th><th>Deals</th><th>Revenue</th></tr>"
    );
    for row in &board {
        let rev = row
            .total_revenue_cents
            .map(format_dollars)
            .unwrap_or_else(|| "$0.00".to_string());
        let _ = write!(
            body,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{rev}</td></tr>",
            escape_html(&row.full_name),
            escape_html(&row.location_name),
            row.deals_closed,
        );
    }
    body.push_str("</table><h2>Recent Sales</h2><table><tr><th>Sold At</th><th>Vehicle</th><th>Buyer</th><th>Salesperson</th><th>Price</th></tr>");
    if recent.is_empty() {
        body.push_str("<tr><td colspan=\"5\">No sales yet.</td></tr>");
    }
    for sale in &recent {
        let _ = write!(
            body,
            "<tr><td>{}</td><td>{} {} {}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            escape_html(&sale.sold_at),
            sale.year,
            escape_html(&sale.make),
            escape_html(&sale.model),
            escape_html(&sale.customer_name),
            escape_html(&sale.salesperson_name),
            format_dollars(sale.sale_price_cents),
        );
    }
    body.push_str(
        "</table><h2>Import Makes</h2>\
<form method=\"post\" action=\"/makes/import\">\
<textarea name=\"rows\" rows=\"3\" cols=\"32\" placeholder=\"100,Rivian,USA&#10;101,Lucid,USA\"></textarea>\
<br><button type=\"submit\">Import</button></form>",
    );
    Ok(Response::html(page("Staff Dashboard", &body)))
}
