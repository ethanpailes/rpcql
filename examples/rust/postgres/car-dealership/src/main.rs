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
use tokio::net::TcpListener;
use tokio_postgres::NoTls;
use uuid::Uuid;

const SCHEMA_SQL: &str = include_str!("../schema.sql");
const SEED_SQL: &str = include_str!("../seed.sql");
const QUERIES_SQL: &str = include_str!("../rpcql/sql/queries.sql");

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?;
    runtime.block_on(run())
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

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let setup = env::args().any(|arg| arg == "--setup");
    let database_url = env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres@127.0.0.1:5432/car_dealership".to_string());

    let (mut client, connection) = tokio_postgres::connect(&database_url, NoTls).await?;
    tokio::spawn(async move {
        if let Err(err) = connection.await {
            eprintln!("postgres connection error: {err}");
        }
    });

    if setup {
        client
            .batch_execute("CREATE EXTENSION IF NOT EXISTS rpcql_pg_ext;")
            .await?;
        client.batch_execute(SCHEMA_SQL).await?;
        client.batch_execute(SEED_SQL).await?;
    }
    client.batch_execute(QUERIES_SQL).await?;

    let addr = env::var("ADDR").unwrap_or_else(|_| "127.0.0.1:8080".to_string());
    let listener = TcpListener::bind(&addr).await?;
    println!("Listening on http://{addr}");

    loop {
        let (mut stream, _) = match listener.accept().await {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("accept error: {err}");
                continue;
            }
        };
        let req = match read_request(&mut stream).await {
            Ok(Some(req)) => req,
            Ok(None) => continue,
            Err(err) => {
                eprintln!("read error: {err}");
                continue;
            }
        };
        let resp = route(&mut client, &req)
            .await
            .unwrap_or_else(|err| Response::text(500, "Internal Server Error", err));
        if let Err(err) = write_response(&mut stream, &resp).await {
            eprintln!("write error: {err}");
        }
    }
}

async fn route(client: &mut tokio_postgres::Client, req: &Request) -> Result<Response, String> {
    let segments: Vec<&str> = req
        .path
        .trim_matches('/')
        .split('/')
        .filter(|seg| !seg.is_empty())
        .collect();

    match (req.method.as_str(), segments.as_slice()) {
        ("GET", []) => handle_index(client, req).await,
        ("GET", ["staff"]) => handle_staff(client, req).await,
        ("GET", ["vehicles", id]) => handle_vehicle(client, id).await,
        ("POST", ["vehicles", id, "patch"]) => handle_patch(client, id, req).await,
        ("POST", ["vehicles", id, "test-drives"]) => handle_book_test_drive(client, id, req).await,
        ("POST", ["vehicles", id, "sell"]) => handle_sell(client, id, req).await,
        ("POST", ["test-drives", id, "delete"]) => handle_delete_test_drive(client, id).await,
        ("POST", ["makes", "import"]) => handle_import_makes(client, req).await,
        _ => Ok(Response::text(404, "Not Found", "not found")),
    }
}

async fn handle_index(client: &tokio_postgres::Client, req: &Request) -> Result<Response, String> {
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

    let inv_client = InventoryClient::new(client);
    let vehicles = inv_client
        .search_inventory(filter)
        .await
        .map_err(|err| err.to_string())?;
    let makes = inv_client
        .counts_by_make(None)
        .await
        .map_err(|err| err.to_string())?;
    let styles = inv_client
        .counts_by_body_style()
        .await
        .map_err(|err| err.to_string())?;
    let locations = ShowroomClient::new(client)
        .list_locations()
        .await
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
            vehicle.id,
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

async fn handle_vehicle(client: &tokio_postgres::Client, id: &str) -> Result<Response, String> {
    let Ok(vehicle_id) = Uuid::parse_str(id) else {
        return Ok(Response::text(404, "Not Found", "vehicle not found"));
    };
    let mut rows = InventoryClient::new(client)
        .get_vehicle(vehicle_id)
        .await
        .map_err(|err| err.to_string())?;
    let Some(vehicle) = rows.pop() else {
        return Ok(Response::text(404, "Not Found", "vehicle not found"));
    };

    let title = format!("{} {} {}", vehicle.year, vehicle.make, vehicle.model);
    let vid = vehicle.id;
    let mut body = format!(
        "<h1>{}</h1>\
<p><strong>Status:</strong> {} | <strong>Price:</strong> {} | <strong>Mileage:</strong> {} mi</p>\
<p><strong>VIN:</strong> {} | <strong>Color:</strong> {} | <strong>Condition:</strong> {} | <strong>Fuel:</strong> {} | <strong>Style:</strong> {}</p>\
<p><strong>Notes:</strong> {}</p>\
<p><strong>Location:</strong> {}, {}, {} ({})</p>\
<fieldset><legend>Update Listing</legend>\
<form method=\"post\" action=\"/vehicles/{vid}/patch\">\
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
<form method=\"post\" action=\"/vehicles/{vid}/test-drives\">\
<label>Name: <input type=\"text\" name=\"name\" required></label>\
<label>Email: <input type=\"email\" name=\"email\" required></label>\
<label>Phone: <input type=\"text\" name=\"phone\"></label>\
<label>When (ISO): <input type=\"text\" name=\"scheduled_for\" value=\"2026-03-01T14:00:00Z\" required></label>\
<button type=\"submit\">Schedule</button></form></fieldset>\
<fieldset><legend>Record Sale</legend>\
<form method=\"post\" action=\"/vehicles/{vid}/sell\">\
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

async fn handle_patch(
    client: &tokio_postgres::Client,
    id: &str,
    req: &Request,
) -> Result<Response, String> {
    let Ok(vehicle_id) = Uuid::parse_str(id) else {
        return Ok(Response::text(404, "Not Found", "vehicle not found"));
    };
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
    InventoryClient::new(client)
        .update_vehicle(vehicle_id, patch)
        .await
        .map_err(|err| err.to_string())?;
    Ok(Response::redirect(format!("/vehicles/{vehicle_id}")))
}

async fn handle_book_test_drive(
    client: &mut tokio_postgres::Client,
    id: &str,
    req: &Request,
) -> Result<Response, String> {
    let Ok(vehicle_id) = Uuid::parse_str(id) else {
        return Ok(Response::text(404, "Not Found", "vehicle not found"));
    };
    let name = req.form.get("name").cloned().unwrap_or_default();
    let email = req.form.get("email").cloned().unwrap_or_default();
    let phone = req
        .form
        .get("phone")
        .map(|val| val.trim().to_string())
        .filter(|val| !val.is_empty());
    let scheduled_for = req.form.get("scheduled_for").cloned().unwrap_or_default();

    let tx = client.transaction().await.map_err(|err| err.to_string())?;
    let available = tx
        .query_opt(
            "SELECT 1 FROM vehicles WHERE id = $1 AND status = 'available' FOR UPDATE",
            &[&vehicle_id],
        )
        .await
        .map_err(|err| err.to_string())?;
    if available.is_none() {
        return Ok(Response::text(409, "Conflict", "vehicle is not available"));
    }

    let showroom_client = ShowroomClient::new(&tx);
    let mut customer_rows = match showroom_client
        .upsert_customer(Uuid::new_v4(), name, email, phone)
        .await
    {
        Ok(rows) => rows,
        Err(err) => return Ok(Response::text(400, "Bad Request", err.to_string())),
    };
    let customer_id = customer_rows
        .pop()
        .ok_or_else(|| "upsert_customer returned no row".to_string())?
        .id;
    showroom_client
        .insert_test_drive(Uuid::new_v4(), vehicle_id, customer_id, None, scheduled_for)
        .await
        .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(Response::redirect("/staff"))
}

async fn handle_sell(
    client: &mut tokio_postgres::Client,
    id: &str,
    req: &Request,
) -> Result<Response, String> {
    let Ok(vehicle_id) = Uuid::parse_str(id) else {
        return Ok(Response::text(404, "Not Found", "vehicle not found"));
    };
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

    let tx = client.transaction().await.map_err(|err| err.to_string())?;
    let updated = InventoryClient::new(&tx)
        .mark_vehicle_sold(vehicle_id)
        .await
        .map_err(|err| err.to_string())?;
    if updated == 0 {
        return Ok(Response::text(409, "Conflict", "vehicle is not available"));
    }

    let showroom_client = ShowroomClient::new(&tx);
    let mut customer_rows = match showroom_client
        .upsert_customer(Uuid::new_v4(), name, email, None)
        .await
    {
        Ok(rows) => rows,
        Err(err) => return Ok(Response::text(400, "Bad Request", err.to_string())),
    };
    let customer_id = customer_rows
        .pop()
        .ok_or_else(|| "upsert_customer returned no row".to_string())?
        .id;
    SalesClient::new(&tx)
        .record_sale(
            Uuid::new_v4(),
            vehicle_id,
            customer_id,
            salesperson_id,
            sale_dollars * 100,
        )
        .await
        .map_err(|err| err.to_string())?;
    showroom_client
        .cancel_scheduled_test_drives(vehicle_id)
        .await
        .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(Response::redirect("/staff"))
}

async fn handle_delete_test_drive(
    client: &tokio_postgres::Client,
    id: &str,
) -> Result<Response, String> {
    let Ok(test_drive_id) = Uuid::parse_str(id) else {
        return Ok(Response::text(400, "Bad Request", "invalid test drive id"));
    };
    ShowroomClient::new(client)
        .delete_test_drive(test_drive_id)
        .await
        .map_err(|err| err.to_string())?;
    Ok(Response::redirect("/staff"))
}

async fn handle_import_makes(
    client: &tokio_postgres::Client,
    req: &Request,
) -> Result<Response, String> {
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
    InventoryClient::new(client)
        .import_makes(makes)
        .await
        .map_err(|err| err.to_string())?;
    Ok(Response::redirect("/staff"))
}

async fn handle_staff(client: &tokio_postgres::Client, req: &Request) -> Result<Response, String> {
    let show_all = req.query.get("all").map(String::as_str) == Some("1");
    let sort_key = req.query.get("sort").map(String::as_str).unwrap_or("revenue");
    let sort = match sort_key {
        "deals" => LeaderboardSort::DealsDesc,
        "name" => LeaderboardSort::NameAsc,
        _ => LeaderboardSort::RevenueDesc,
    };

    let drives = ShowroomClient::new(client)
        .list_test_drives(None, Some("scheduled".to_string()))
        .await
        .map_err(|err| err.to_string())?;
    let sales_client = SalesClient::new(client);
    let board = sales_client
        .salesperson_leaderboard(None, !show_all, sort)
        .await
        .map_err(|err| err.to_string())?;
    let recent = sales_client
        .recent_sales(10)
        .await
        .map_err(|err| err.to_string())?;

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
            drive.vehicle_id,
            drive.vehicle_year,
            escape_html(&drive.make),
            escape_html(&drive.model),
            escape_html(&drive.customer_name),
            escape_html(&drive.customer_email),
            escape_html(&drive.location_name),
            escape_html(drive.salesperson_name.as_deref().unwrap_or("unassigned")),
            drive.id,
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
