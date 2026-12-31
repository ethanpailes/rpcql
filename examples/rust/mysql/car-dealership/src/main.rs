#[allow(dead_code)]
mod rpc;
mod rpcql;

use rpc::{RpcContext, RpcResult, RpcServer, Status, log_result};
use rpcql::inventory::{
    CatalogOverview, GetVehicleRow, InventoryClient, InventoryFilter, InventorySort, NewMake,
    Patch, PriceRankedInventoryRow, SearchInventoryRow, VehiclePatch,
};
use rpcql::sales::{LeaderboardSort, RecentSalesRow, SalesClient, SalespersonLeaderboardRow};
use rpcql::showroom::{ListLocationsRow, RequireLocationRow, ShowroomClient};
use rpcql_mysql::MysqlScalar;
use std::env;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Minimal session interface bridging any MySQL driver (e.g. `mysql::Conn`) to this example.
#[allow(dead_code)]
pub trait DbSession {
    type Error: std::fmt::Display;

    fn query(
        &mut self,
        sql: &str,
        params: &[Option<MysqlScalar>],
    ) -> Result<Vec<Vec<Option<MysqlScalar>>>, Self::Error>;

    fn execute(&mut self, sql: &str, params: &[Option<MysqlScalar>]) -> Result<u64, Self::Error>;

    fn begin(&mut self) -> Result<(), Self::Error>;
    fn commit(&mut self) -> Result<(), Self::Error>;
    fn rollback(&mut self) -> Result<(), Self::Error>;
}

struct SessionRef<'session, Session>(&'session mut Session);

macro_rules! impl_mysql_executor {
    ($trait_path:path) => {
        impl<Session: DbSession> $trait_path for SessionRef<'_, Session> {
            type Error = Session::Error;

            fn query(
                &mut self,
                sql: &str,
                params: &[Option<MysqlScalar>],
            ) -> Result<Vec<Vec<Option<MysqlScalar>>>, Self::Error> {
                self.0.query(sql, params)
            }

            fn execute(
                &mut self,
                sql: &str,
                params: &[Option<MysqlScalar>],
            ) -> Result<u64, Self::Error> {
                self.0.execute(sql, params)
            }
        }
    };
}

impl_mysql_executor!(rpcql::inventory::MysqlExecutor);
impl_mysql_executor!(rpcql::showroom::MysqlExecutor);
impl_mysql_executor!(rpcql::sales::MysqlExecutor);

static ID_COUNTER: AtomicU64 = AtomicU64::new(1);

#[allow(dead_code)]
fn new_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let seq = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("id-{nanos:x}-{seq}")
}

#[allow(dead_code)]
fn format_dollars(cents: i64) -> String {
    format!("${}.{:02}", cents / 100, (cents % 100).abs())
}

#[allow(dead_code)]
fn internal_err(err: impl std::fmt::Display) -> Status {
    Status::internal(err.to_string())
}

#[allow(dead_code)]
pub struct UpdateVehicleRequest {
    pub vehicle_id: String,
    pub patch: VehiclePatch,
}

#[allow(dead_code)]
pub struct BookTestDriveRequest {
    pub vehicle_id: String,
    pub customer_name: String,
    pub customer_email: String,
    pub customer_phone: Option<String>,
    pub salesperson_id: Option<i64>,
    pub scheduled_for: String,
}

#[allow(dead_code)]
pub struct BookTestDriveResponse {
    pub test_drive_id: String,
    pub customer_id: String,
}

#[allow(dead_code)]
pub struct RecordSaleRequest {
    pub vehicle_id: String,
    pub customer_name: String,
    pub customer_email: String,
    pub salesperson_id: i64,
    pub sale_price_cents: i64,
}

#[allow(dead_code)]
pub struct RecordSaleResponse {
    pub sale_id: String,
    pub customer_id: String,
    pub cancelled_test_drives: u64,
}

#[allow(dead_code)]
pub struct GetSalesDashboardRequest {
    pub location_id: Option<i64>,
    pub active_only: bool,
    pub sort: LeaderboardSort,
    pub recent_limit: i64,
}

#[allow(dead_code)]
pub struct GetSalesDashboardResponse {
    pub leaderboard: Vec<SalespersonLeaderboardRow>,
    pub recent_sales: Vec<RecentSalesRow>,
}

#[allow(dead_code)]
pub fn verify_schema<Session: DbSession>(
    session: &mut Session,
    columns: &[rpcql_mysql::MysqlColumnInfo],
) -> RpcResult<()> {
    let mut exec = SessionRef(session);
    InventoryClient::new(&mut exec)
        .map_err(internal_err)?
        .verify_schema(columns)
        .map_err(|err| Status::failed_precondition(err.to_string()))
}

#[allow(dead_code)]
fn handle_search_inventory<Session: DbSession>(
    session: &mut Session,
    _ctx: &RpcContext,
    filter: InventoryFilter,
) -> RpcResult<Vec<SearchInventoryRow>> {
    let mut exec = SessionRef(session);
    InventoryClient::new(&mut exec)
        .map_err(internal_err)?
        .search_inventory(filter)
        .map_err(internal_err)
}

#[allow(dead_code)]
fn handle_get_catalog_overview<Session: DbSession>(
    session: &mut Session,
    _ctx: &RpcContext,
    location_id: Option<i64>,
) -> RpcResult<CatalogOverview> {
    let mut exec = SessionRef(session);
    InventoryClient::new(&mut exec)
        .map_err(internal_err)?
        .catalog_overview(location_id)
        .map_err(internal_err)
}

#[allow(dead_code)]
fn handle_get_price_ranked_inventory<Session: DbSession>(
    session: &mut Session,
    _ctx: &RpcContext,
    location_id: Option<i64>,
) -> RpcResult<Vec<PriceRankedInventoryRow>> {
    let mut exec = SessionRef(session);
    InventoryClient::new(&mut exec)
        .map_err(internal_err)?
        .price_ranked_inventory(location_id)
        .map_err(internal_err)
}

#[allow(dead_code)]
fn handle_get_vehicle<Session: DbSession>(
    session: &mut Session,
    _ctx: &RpcContext,
    vehicle_id: String,
) -> RpcResult<GetVehicleRow> {
    let mut exec = SessionRef(session);
    InventoryClient::new(&mut exec)
        .map_err(internal_err)?
        .get_vehicle(vehicle_id.clone())
        .map_err(internal_err)?
        .ok_or_else(|| Status::not_found(format!("vehicle {vehicle_id} not found")))
}

#[allow(dead_code)]
fn handle_get_location<Session: DbSession>(
    session: &mut Session,
    _ctx: &RpcContext,
    location_id: i64,
) -> RpcResult<RequireLocationRow> {
    let mut exec = SessionRef(session);
    let result = ShowroomClient::new(&mut exec)
        .map_err(internal_err)?
        .require_location(location_id);
    match result {
        Ok(location) => Ok(location),
        Err(rpcql::showroom::Error::Mysql(rpcql_mysql::MysqlError::Module(message)))
            if message.contains("expected exactly 1 row, got 0") =>
        {
            Err(Status::not_found(format!("location {location_id} not found")))
        }
        Err(err) => Err(internal_err(err)),
    }
}

#[allow(dead_code)]
fn handle_list_locations<Session: DbSession>(
    session: &mut Session,
    _ctx: &RpcContext,
    (): (),
) -> RpcResult<Vec<ListLocationsRow>> {
    let mut exec = SessionRef(session);
    ShowroomClient::new(&mut exec)
        .map_err(internal_err)?
        .list_locations()
        .map_err(internal_err)
}

#[allow(dead_code)]
fn handle_update_vehicle<Session: DbSession>(
    session: &mut Session,
    _ctx: &RpcContext,
    request: UpdateVehicleRequest,
) -> RpcResult<u64> {
    let mut exec = SessionRef(session);
    let updated_rows = InventoryClient::new(&mut exec)
        .map_err(internal_err)?
        .update_vehicle(request.vehicle_id.clone(), request.patch)
        .map_err(internal_err)?;
    if updated_rows == 0 {
        return Err(Status::not_found(format!("vehicle {} not found", request.vehicle_id)));
    }
    Ok(updated_rows)
}

#[allow(dead_code)]
fn handle_import_makes<Session: DbSession>(
    session: &mut Session,
    _ctx: &RpcContext,
    makes: Vec<NewMake>,
) -> RpcResult<u64> {
    let mut exec = SessionRef(session);
    InventoryClient::new(&mut exec)
        .map_err(internal_err)?
        .import_makes(makes)
        .map_err(internal_err)
}

#[allow(dead_code)]
fn handle_book_test_drive<Session: DbSession>(
    session: &mut Session,
    _ctx: &RpcContext,
    request: BookTestDriveRequest,
) -> RpcResult<BookTestDriveResponse> {
    if request.customer_name.trim().is_empty()
        || request.customer_email.trim().is_empty()
        || request.scheduled_for.trim().is_empty()
    {
        return Err(Status::invalid_argument(
            "customer_name, customer_email, and scheduled_for are required",
        ));
    }

    session.begin().map_err(internal_err)?;
    let outcome = (|| -> RpcResult<BookTestDriveResponse> {
        let locked = session
            .query(
                "SELECT 1 FROM vehicles WHERE id = ? AND status = 'available' FOR UPDATE",
                &[Some(MysqlScalar::Text(request.vehicle_id.clone()))],
            )
            .map_err(internal_err)?;
        if locked.is_empty() {
            return Err(Status::failed_precondition(format!(
                "vehicle {} is not available",
                request.vehicle_id
            )));
        }

        let mut exec = SessionRef(session);
        let mut showroom_client = ShowroomClient::new(&mut exec).map_err(internal_err)?;
        showroom_client
            .upsert_customer(
                new_id(),
                request.customer_name,
                request.customer_email.clone(),
                request.customer_phone,
            )
            .map_err(internal_err)?;
        let customer_id = showroom_client
            .get_customer_by_email(request.customer_email)
            .map_err(internal_err)?
            .ok_or_else(|| Status::internal("customer not found after upsert"))?
            .id;

        let test_drive_id = new_id();
        showroom_client
            .insert_test_drive(
                test_drive_id.clone(),
                request.vehicle_id,
                customer_id.clone(),
                request.salesperson_id,
                request.scheduled_for,
            )
            .map_err(internal_err)?;
        Ok(BookTestDriveResponse { test_drive_id, customer_id })
    })();

    match outcome {
        Ok(response) => {
            session.commit().map_err(internal_err)?;
            Ok(response)
        }
        Err(status) => {
            let _ = session.rollback();
            Err(status)
        }
    }
}

#[allow(dead_code)]
fn handle_cancel_test_drive<Session: DbSession>(
    session: &mut Session,
    _ctx: &RpcContext,
    test_drive_id: String,
) -> RpcResult<u64> {
    let mut exec = SessionRef(session);
    let deleted_rows = ShowroomClient::new(&mut exec)
        .map_err(internal_err)?
        .delete_test_drive(test_drive_id.clone())
        .map_err(internal_err)?;
    if deleted_rows == 0 {
        return Err(Status::not_found(format!("test drive {test_drive_id} not found")));
    }
    Ok(deleted_rows)
}

#[allow(dead_code)]
fn handle_record_sale<Session: DbSession>(
    session: &mut Session,
    _ctx: &RpcContext,
    request: RecordSaleRequest,
) -> RpcResult<RecordSaleResponse> {
    if request.customer_name.trim().is_empty()
        || request.customer_email.trim().is_empty()
        || request.sale_price_cents <= 0
    {
        return Err(Status::invalid_argument(
            "customer_name, customer_email, and positive sale_price_cents are required",
        ));
    }

    session.begin().map_err(internal_err)?;
    let outcome = (|| -> RpcResult<RecordSaleResponse> {
        let updated = {
            let mut exec = SessionRef(session);
            InventoryClient::new(&mut exec)
                .map_err(internal_err)?
                .mark_vehicle_sold(request.vehicle_id.clone())
                .map_err(internal_err)?
        };
        if updated == 0 {
            return Err(Status::failed_precondition(format!(
                "vehicle {} is not available for sale",
                request.vehicle_id
            )));
        }

        let (cancelled_test_drives, customer_id) = {
            let mut exec = SessionRef(session);
            let mut showroom_client = ShowroomClient::new(&mut exec).map_err(internal_err)?;
            let cancelled = showroom_client
                .cancel_scheduled_test_drives(request.vehicle_id.clone())
                .map_err(internal_err)?;
            showroom_client
                .upsert_customer(
                    new_id(),
                    request.customer_name,
                    request.customer_email.clone(),
                    None,
                )
                .map_err(internal_err)?;
            let customer_id = showroom_client
                .get_customer_by_email(request.customer_email)
                .map_err(internal_err)?
                .ok_or_else(|| Status::internal("customer not found after upsert"))?
                .id;
            (cancelled, customer_id)
        };

        let sale_id = new_id();
        {
            let mut exec = SessionRef(session);
            SalesClient::new(&mut exec)
                .map_err(internal_err)?
                .record_sale(
                    sale_id.clone(),
                    request.vehicle_id,
                    customer_id.clone(),
                    request.salesperson_id,
                    request.sale_price_cents,
                )
                .map_err(internal_err)?;
        }

        Ok(RecordSaleResponse { sale_id, customer_id, cancelled_test_drives })
    })();

    match outcome {
        Ok(response) => {
            session.commit().map_err(internal_err)?;
            Ok(response)
        }
        Err(status) => {
            let _ = session.rollback();
            Err(status)
        }
    }
}

#[allow(dead_code)]
fn handle_get_sales_dashboard<Session: DbSession>(
    session: &mut Session,
    _ctx: &RpcContext,
    request: GetSalesDashboardRequest,
) -> RpcResult<GetSalesDashboardResponse> {
    if request.recent_limit <= 0 {
        return Err(Status::invalid_argument("recent_limit must be positive"));
    }
    let mut exec = SessionRef(session);
    let mut sales_client = SalesClient::new(&mut exec).map_err(internal_err)?;
    let leaderboard = sales_client
        .salesperson_leaderboard(request.location_id, request.active_only, request.sort)
        .map_err(internal_err)?;
    let recent_sales = sales_client
        .recent_sales(request.recent_limit)
        .map_err(internal_err)?;
    Ok(GetSalesDashboardResponse { leaderboard, recent_sales })
}

#[allow(dead_code)]
pub fn build_server<Session: DbSession + 'static>() -> RpcServer<Session> {
    let mut server = RpcServer::new();
    server.register("SearchInventory", handle_search_inventory);
    server.register("GetCatalogOverview", handle_get_catalog_overview);
    server.register("GetPriceRankedInventory", handle_get_price_ranked_inventory);
    server.register("GetVehicle", handle_get_vehicle);
    server.register("GetLocation", handle_get_location);
    server.register("ListLocations", handle_list_locations);
    server.register("UpdateVehicle", handle_update_vehicle);
    server.register("ImportMakes", handle_import_makes);
    server.register("BookTestDrive", handle_book_test_drive);
    server.register("CancelTestDrive", handle_cancel_test_drive);
    server.register("RecordSale", handle_record_sale);
    server.register("GetSalesDashboard", handle_get_sales_dashboard);
    server
}

#[allow(dead_code)]
pub fn run_demo<Session: DbSession + 'static>(session: &mut Session) {
    let server = build_server::<Session>();
    let camry_id = "00000000-0000-4000-8000-000000000101";
    let civic_id = "00000000-0000-4000-8000-000000000103";
    let rivian_id = "00000000-0000-4000-8000-000000000105";
    let sold_id = "00000000-0000-4000-8000-000000000106";
    let missing_id = "00000000-0000-4000-8000-000000000999";

    let ctx = RpcContext::new("req-01");
    let result: RpcResult<Vec<ListLocationsRow>> = server.call(session, &ctx, "ListLocations", ());
    log_result(&ctx, "ListLocations", result, |locations| {
        let names: Vec<String> = locations
            .iter()
            .map(|loc| format!("{} ({} avail)", loc.name, loc.available_vehicles))
            .collect();
        names.join(", ")
    });

    let ctx = RpcContext::new("req-02");
    let result: RpcResult<RequireLocationRow> = server.call(session, &ctx, "GetLocation", 1_i64);
    log_result(&ctx, "GetLocation(1)", result, |location| {
        format!("{} — {}, {}", location.name, location.city, location.state)
    });

    let ctx = RpcContext::new("req-03");
    let result: RpcResult<RequireLocationRow> = server.call(session, &ctx, "GetLocation", 999_i64);
    log_result(&ctx, "GetLocation(999)", result, |location| location.name.clone());

    let ctx = RpcContext::new("req-04");
    let result: RpcResult<CatalogOverview> =
        server.call(session, &ctx, "GetCatalogOverview", None::<i64>);
    log_result(&ctx, "GetCatalogOverview", result, |overview| {
        let featured = overview
            .featured_pick
            .as_ref()
            .map(|pick| {
                format!(
                    "{} {} {} @ {}",
                    pick.year,
                    pick.make,
                    pick.model,
                    format_dollars(pick.price_cents)
                )
            })
            .unwrap_or_else(|| "none".to_string());
        format!(
            "{} makes, {} body styles, featured: {featured}",
            overview.makes.len(),
            overview.body_styles.len()
        )
    });

    let ctx = RpcContext::new("req-05");
    let result: RpcResult<Vec<PriceRankedInventoryRow>> =
        server.call(session, &ctx, "GetPriceRankedInventory", None::<i64>);
    log_result(&ctx, "GetPriceRankedInventory", result, |rows| {
        let summary: Vec<String> = rows
            .iter()
            .map(|row| {
                let prev = row
                    .prev_price_cents
                    .map(format_dollars)
                    .unwrap_or_else(|| "-".to_string());
                let running = row
                    .running_make_total_cents
                    .map(format_dollars)
                    .unwrap_or_else(|| "-".to_string());
                format!(
                    "{} #{} {} {} (prev {prev}, sum {running})",
                    row.make,
                    row.rank_in_make,
                    row.model,
                    format_dollars(row.price_cents)
                )
            })
            .collect();
        summary.join("; ")
    });

    let ctx = RpcContext::new("req-06");
    let result: RpcResult<Vec<SearchInventoryRow>> = server.call(
        session,
        &ctx,
        "SearchInventory",
        InventoryFilter {
            makes: Vec::new(),
            body_styles: Vec::new(),
            conditions: Vec::new(),
            fuel_types: vec!["hybrid".to_string()],
            location_id: None,
            min_year: None,
            max_year: None,
            min_price_cents: None,
            max_price_cents: None,
            max_mileage: None,
            include_unavailable: false,
            sort: InventorySort::PriceAsc,
            limit: Some(10),
            offset: 0,
        },
    );
    log_result(&ctx, "SearchInventory(hybrid)", result, |vehicles| {
        let labels: Vec<String> = vehicles
            .iter()
            .map(|vehicle| {
                format!(
                    "{} {} {} {}",
                    vehicle.year,
                    vehicle.make,
                    vehicle.model,
                    format_dollars(vehicle.price_cents)
                )
            })
            .collect();
        format!("{} match(es): {}", vehicles.len(), labels.join(", "))
    });

    let ctx = RpcContext::new("req-07");
    let result: RpcResult<GetVehicleRow> =
        server.call(session, &ctx, "GetVehicle", camry_id.to_string());
    log_result(&ctx, "GetVehicle(hit)", result, |vehicle| {
        format!(
            "{} {} {} ({}, {})",
            vehicle.year,
            vehicle.make,
            vehicle.model,
            vehicle.status,
            format_dollars(vehicle.price_cents)
        )
    });

    let ctx = RpcContext::new("req-08");
    let result: RpcResult<GetVehicleRow> =
        server.call(session, &ctx, "GetVehicle", missing_id.to_string());
    log_result(&ctx, "GetVehicle(miss)", result, |vehicle| vehicle.model.clone());

    let ctx = RpcContext::new("req-09");
    let result: RpcResult<u64> = server.call(
        session,
        &ctx,
        "ImportMakes",
        vec![
            NewMake { id: 100, name: "Lucid".to_string(), country: "USA".to_string() },
            NewMake { id: 101, name: "Toyota".to_string(), country: "Japan".to_string() },
        ],
    );
    log_result(&ctx, "ImportMakes", result, |inserted_rows| {
        format!("inserted {inserted_rows} row(s) (duplicate ignored)")
    });

    let ctx = RpcContext::new("req-10");
    let result: RpcResult<u64> = server.call(
        session,
        &ctx,
        "UpdateVehicle",
        UpdateVehicleRequest {
            vehicle_id: civic_id.to_string(),
            patch: VehiclePatch {
                price_cents: Patch::Set(2_140_000),
                mileage: Patch::Keep,
                featured: Patch::Keep,
                notes: Patch::Set(Some("Freshly detailed.".to_string())),
            },
        },
    );
    log_result(&ctx, "UpdateVehicle(hit)", result, |updated_rows| {
        format!("updated {updated_rows} row(s)")
    });

    let ctx = RpcContext::new("req-11");
    let result: RpcResult<u64> = server.call(
        session,
        &ctx,
        "UpdateVehicle",
        UpdateVehicleRequest {
            vehicle_id: missing_id.to_string(),
            patch: VehiclePatch {
                price_cents: Patch::Keep,
                mileage: Patch::Keep,
                featured: Patch::Keep,
                notes: Patch::Keep,
            },
        },
    );
    log_result(&ctx, "UpdateVehicle(miss)", result, |updated_rows| {
        format!("updated {updated_rows} row(s)")
    });

    let ctx = RpcContext::new("req-12");
    let result: RpcResult<BookTestDriveResponse> = server.call(
        session,
        &ctx,
        "BookTestDrive",
        BookTestDriveRequest {
            vehicle_id: camry_id.to_string(),
            customer_name: "Samira Chen".to_string(),
            customer_email: "samira@example.com".to_string(),
            customer_phone: Some("503-555-0177".to_string()),
            salesperson_id: Some(1),
            scheduled_for: "2026-04-10T15:00:00Z".to_string(),
        },
    );
    let booked = log_result(&ctx, "BookTestDrive", result, |resp| {
        format!("test_drive_id={}, customer_id={}", resp.test_drive_id, resp.customer_id)
    });

    if let Some(booking) = booked {
        let ctx = RpcContext::new("req-13");
        let result: RpcResult<u64> =
            server.call(session, &ctx, "CancelTestDrive", booking.test_drive_id.clone());
        log_result(&ctx, "CancelTestDrive(hit)", result, |deleted_rows| {
            format!("deleted {deleted_rows} row(s)")
        });

        let ctx = RpcContext::new("req-14");
        let result: RpcResult<u64> =
            server.call(session, &ctx, "CancelTestDrive", booking.test_drive_id);
        log_result(&ctx, "CancelTestDrive(miss)", result, |deleted_rows| {
            format!("deleted {deleted_rows} row(s)")
        });
    }

    let ctx = RpcContext::new("req-15");
    let result: RpcResult<RecordSaleResponse> = server.call(
        session,
        &ctx,
        "RecordSale",
        RecordSaleRequest {
            vehicle_id: rivian_id.to_string(),
            customer_name: "Alex Rivera".to_string(),
            customer_email: "alex@example.com".to_string(),
            salesperson_id: 2,
            sale_price_cents: 7_850_000,
        },
    );
    log_result(&ctx, "RecordSale(available)", result, |resp| {
        format!(
            "sale_id={}, customer_id={}, cancelled_test_drives={}",
            resp.sale_id, resp.customer_id, resp.cancelled_test_drives
        )
    });

    let ctx = RpcContext::new("req-16");
    let result: RpcResult<RecordSaleResponse> = server.call(
        session,
        &ctx,
        "RecordSale",
        RecordSaleRequest {
            vehicle_id: sold_id.to_string(),
            customer_name: "Alex Rivera".to_string(),
            customer_email: "alex@example.com".to_string(),
            salesperson_id: 2,
            sale_price_cents: 1_950_000,
        },
    );
    log_result(&ctx, "RecordSale(already_sold)", result, |resp| resp.sale_id.clone());

    let ctx = RpcContext::new("req-17");
    let result: RpcResult<GetSalesDashboardResponse> = server.call(
        session,
        &ctx,
        "GetSalesDashboard",
        GetSalesDashboardRequest {
            location_id: None,
            active_only: true,
            sort: LeaderboardSort::RevenueDesc,
            recent_limit: 5,
        },
    );
    log_result(&ctx, "GetSalesDashboard", result, |resp| {
        let leaders: Vec<String> = resp
            .leaderboard
            .iter()
            .map(|row| {
                let revenue = row
                    .total_revenue_cents
                    .map(format_dollars)
                    .unwrap_or_else(|| "$0.00".to_string());
                format!("{}: {} deals ({revenue})", row.full_name, row.deals_closed)
            })
            .collect();
        format!(
            "leaderboard=[{}], recent_sales={}",
            leaders.join(", "),
            resp.recent_sales.len()
        )
    });
}

fn main() -> ExitCode {
    let setup = env::args().any(|arg| arg == "--setup");
    let database_url = env::var("DATABASE_URL")
        .unwrap_or_else(|_| "mysql://root@127.0.0.1:3306/car_dealership".to_string());
    eprintln!(
        "This example is driver-agnostic so it compiles without fetching an external MySQL crate.\n\
         Implement `DbSession` for your preferred driver (e.g. `mysql::Conn`), call `verify_schema(&mut session, ...)`,\n\
         and run `run_demo(&mut session)` (see README.md).\n\
         Configured DATABASE_URL={database_url} (setup={setup})."
    );
    ExitCode::FAILURE
}
