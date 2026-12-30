use car_dealership::db::{
    DbError, DealershipDb,
    inventory::{InventoryFilter, InventorySort, Patch, VehiclePatch},
    sales::LeaderboardSort,
};
use std::env;
use tokio_postgres::NoTls;
use uuid::Uuid;

const SCHEMA_SQL: &str = include_str!("../schema.sql");
const SEED_SQL: &str = include_str!("../seed.sql");

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?;
    runtime.block_on(run())
}

fn format_dollars(cents: i64) -> String {
    format!("${}.{:02}", cents / 100, (cents % 100).abs())
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let setup = env::args().any(|arg| arg == "--setup");
    let database_url = env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres@127.0.0.1:5432/car_dealership".to_string());

    let (client, connection) = tokio_postgres::connect(&database_url, NoTls).await?;
    tokio::spawn(async move {
        if let Err(err) = connection.await {
            eprintln!("postgres connection error: {err}");
        }
    });

    let mut db = DealershipDb::new(client);
    if setup {
        db.batch_execute("CREATE EXTENSION IF NOT EXISTS rpcql_pg_ext;")
            .await?;
        db.batch_execute(SCHEMA_SQL).await?;
        db.batch_execute(SEED_SQL).await?;
        println!("Applied schema.sql and seed.sql.");
    }
    db.install_rpcql_modules().await?;
    println!("Installed versioned rpcql modules.\n");

    // -------------------------------------------------------------------------
    // Homepage: dealership locations and category counts
    // -------------------------------------------------------------------------
    let locations = db.list_locations().await?;
    println!("== Locations ==");
    for loc in &locations {
        println!(
            "  {} ({}, {}) — {} available",
            loc.name, loc.city, loc.state, loc.available_vehicles
        );
    }
    assert_eq!(locations.len(), 3);
    assert_eq!(locations[0].name, "Downtown Showroom");
    assert_eq!(locations[0].available_vehicles, 3);
    assert_eq!(locations[2].name, "Northside EV Center");
    assert_eq!(locations[2].available_vehicles, 0);

    let makes = db.counts_by_make(None).await?;
    println!("\n== Counts by Make ==");
    for make_count in &makes {
        println!(
            "  {}: {} ({} - {})",
            make_count.make,
            make_count.vehicle_count,
            format_dollars(make_count.min_price_cents.unwrap_or(0)),
            format_dollars(make_count.max_price_cents.unwrap_or(0)),
        );
    }
    let toyota = makes.iter().find(|entry| entry.make == "Toyota").unwrap();
    assert_eq!(toyota.vehicle_count, 2);

    let styles = db.counts_by_body_style().await?;
    println!("\n== Counts by Body Style ==");
    for style_count in &styles {
        println!("  {}: {}", style_count.body_style, style_count.vehicle_count);
    }

    // -------------------------------------------------------------------------
    // Public inventory search (default + filtered + paginated)
    // -------------------------------------------------------------------------
    let all_available = db.search_inventory(InventoryFilter::default()).await?;
    println!("\n== All Available Vehicles ({}) ==", all_available.len());
    for vehicle in &all_available {
        println!(
            "  {} {} {} [{}] — {} ({} mi) @ {}{}",
            vehicle.year,
            vehicle.make,
            vehicle.model,
            vehicle.fuel,
            format_dollars(vehicle.price_cents),
            vehicle.mileage,
            vehicle.location_name,
            if vehicle.featured { " *" } else { "" }
        );
    }
    assert_eq!(all_available.len(), 5);
    assert!(all_available[0].featured);

    let filtered = db
        .search_inventory(InventoryFilter {
            makes: vec!["Toyota".to_string(), "Honda".to_string()],
            max_price_cents: Some(3_100_000),
            sort: InventorySort::PriceAsc,
            ..Default::default()
        })
        .await?;
    println!(
        "\n== Filtered (Toyota/Honda <= $31,000, price asc): {} ==",
        filtered.len()
    );
    for vehicle in &filtered {
        println!(
            "  {} {} {} — {}",
            vehicle.year,
            vehicle.make,
            vehicle.model,
            format_dollars(vehicle.price_cents)
        );
    }
    assert_eq!(filtered.len(), 2);
    assert_eq!(filtered[0].model, "Civic");
    assert_eq!(filtered[1].model, "RAV4");

    // -------------------------------------------------------------------------
    // Vehicle detail page
    // -------------------------------------------------------------------------
    let rivian_id = Uuid::parse_str("00000000-0000-4000-8000-000000000105")?;
    let detail = db
        .get_vehicle(rivian_id)
        .await?
        .expect("seeded Rivian R1S should exist");
    println!(
        "\n== Vehicle Detail ==\n  {} {} {} (VIN {}) — {}\n  Notes: {:?}\n  Contact: {} ({})",
        detail.year,
        detail.make,
        detail.model,
        detail.vin,
        format_dollars(detail.price_cents),
        detail.notes,
        detail.location_name,
        detail.location_phone
    );
    assert_eq!(detail.status, "available");

    // -------------------------------------------------------------------------
    // Write flow: patch vehicle, create customer, schedule test drive, complete sale
    // -------------------------------------------------------------------------
    let patched = db
        .update_vehicle(
            rivian_id,
            VehiclePatch {
                price_cents: Patch::Set(7_900_000),
                notes: Patch::Set(Some("Price reduced; quad-motor AWD.".to_string())),
                ..Default::default()
            },
        )
        .await?
        .expect("patched vehicle should be returned");
    assert_eq!(patched.price_cents, 7_900_000);
    assert_eq!(
        patched.notes.as_deref(),
        Some("Price reduced; quad-motor AWD.")
    );
    assert_eq!(patched.mileage, 45);

    let cleared = db
        .update_vehicle(
            rivian_id,
            VehiclePatch {
                notes: Patch::Set(None),
                ..Default::default()
            },
        )
        .await?
        .expect("patched vehicle should be returned");
    assert_eq!(cleared.price_cents, 7_900_000);
    assert_eq!(cleared.notes, None);

    let customer_id = Uuid::parse_str("00000000-0000-4000-8000-000000000299")?;
    let created_id = db
        .create_customer(
            customer_id,
            "Morgan Lee".to_string(),
            "morgan@example.com".to_string(),
            Some("503-555-0177".to_string()),
        )
        .await?;
    assert_eq!(created_id, customer_id);

    let drive_id = Uuid::parse_str("00000000-0000-4000-8000-000000000399")?;
    db.schedule_test_drive(
        drive_id,
        rivian_id,
        customer_id,
        Some(2),
        "2026-02-03T18:00:00Z".to_string(),
    )
    .await?;

    let drives = db
        .list_test_drives(Some(1), Some("scheduled".to_string()))
        .await?;
    println!("\n== Scheduled Test Drives @ Downtown ({}) ==", drives.len());
    for drive in &drives {
        println!(
            "  {} — {} {} {} for {} (rep: {})",
            drive.scheduled_for,
            drive.vehicle_year,
            drive.make,
            drive.model,
            drive.customer_name,
            drive.salesperson_name.as_deref().unwrap_or("unassigned")
        );
    }
    assert_eq!(drives.len(), 2);
    assert!(drives[0].salesperson_name.is_none());
    assert_eq!(drives[1].salesperson_name.as_deref(), Some("Devon Brooks"));

    let sale_id = Uuid::parse_str("00000000-0000-4000-8000-000000000499")?;
    db.complete_sale(sale_id, rivian_id, customer_id, 2, 7_850_000)
        .await?;

    let dup_sale = db
        .complete_sale(
            Uuid::parse_str("00000000-0000-4000-8000-000000000498")?,
            rivian_id,
            customer_id,
            2,
            7_850_000,
        )
        .await;
    assert!(matches!(dup_sale, Err(DbError::VehicleNotAvailable(id)) if id == rivian_id));

    let sold_detail = db.get_vehicle(rivian_id).await?.unwrap();
    assert_eq!(sold_detail.status, "sold");

    let remaining_drives = db
        .list_test_drives(Some(1), Some("scheduled".to_string()))
        .await?;
    assert_eq!(remaining_drives.len(), 0);

    // -------------------------------------------------------------------------
    // Staff dashboard: leaderboard & recent sales
    // -------------------------------------------------------------------------
    let board = db
        .salesperson_leaderboard(None, true, LeaderboardSort::RevenueDesc)
        .await?;
    println!("\n== Active Salesperson Leaderboard ==");
    for row in &board {
        println!(
            "  {} ({}) — {} deal(s), {}",
            row.full_name,
            row.location_name,
            row.deals_closed,
            row.total_revenue_cents
                .map(format_dollars)
                .unwrap_or_else(|| "$0.00".to_string())
        );
    }
    assert_eq!(board.len(), 3);
    assert_eq!(board[0].full_name, "Devon Brooks");
    assert_eq!(board[0].total_revenue_cents, Some(7_850_000));
    assert_eq!(board[1].full_name, "Maya Lin");
    assert_eq!(board[2].full_name, "Elena Rostova");
    assert_eq!(board[2].deals_closed, 0);
    assert_eq!(board[2].total_revenue_cents, None);

    let recent = db.recent_sales(5).await?;
    println!("\n== Recent Sales ({}) ==", recent.len());
    for sale in &recent {
        println!(
            "  {} — {} {} {} sold to {} by {} for {}",
            sale.sold_at,
            sale.year,
            sale.make,
            sale.model,
            sale.customer_name,
            sale.salesperson_name,
            format_dollars(sale.sale_price_cents)
        );
    }
    assert_eq!(recent.len(), 2);
    assert_eq!(recent[0].sale_id, sale_id);

    println!("\nAll checks passed.");
    Ok(())
}
