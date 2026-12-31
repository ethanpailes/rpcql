#[allow(dead_code)]
mod rpc;
mod rpcql;

use rpc::{RpcContext, RpcResult, Status, call_rpc};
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

/// Minimal session interface bridging any MySQL driver (e.g. `mysql::Conn`) to this service.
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
pub struct SearchInventoryRequest {
    pub filter: InventoryFilter,
}

#[allow(dead_code)]
pub struct SearchInventoryResponse {
    pub vehicles: Vec<SearchInventoryRow>,
}

#[allow(dead_code)]
pub struct GetCatalogOverviewRequest {
    pub location_id: Option<i64>,
}

#[allow(dead_code)]
pub struct GetCatalogOverviewResponse {
    pub overview: CatalogOverview,
}

#[allow(dead_code)]
pub struct GetPriceRankedInventoryRequest {
    pub location_id: Option<i64>,
}

#[allow(dead_code)]
pub struct GetPriceRankedInventoryResponse {
    pub rows: Vec<PriceRankedInventoryRow>,
}

#[allow(dead_code)]
pub struct GetVehicleRequest {
    pub vehicle_id: String,
}

#[allow(dead_code)]
pub struct GetVehicleResponse {
    pub vehicle: GetVehicleRow,
}

#[allow(dead_code)]
pub struct GetLocationRequest {
    pub location_id: i64,
}

#[allow(dead_code)]
pub struct GetLocationResponse {
    pub location: RequireLocationRow,
}

#[allow(dead_code)]
pub struct ListLocationsRequest {}

#[allow(dead_code)]
pub struct ListLocationsResponse {
    pub locations: Vec<ListLocationsRow>,
}

#[allow(dead_code)]
pub struct UpdateVehicleRequest {
    pub vehicle_id: String,
    pub patch: VehiclePatch,
}

#[allow(dead_code)]
pub struct UpdateVehicleResponse {
    pub updated_rows: u64,
}

#[allow(dead_code)]
pub struct ImportMakesRequest {
    pub makes: Vec<NewMake>,
}

#[allow(dead_code)]
pub struct ImportMakesResponse {
    pub inserted_rows: u64,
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
pub struct CancelTestDriveRequest {
    pub test_drive_id: String,
}

#[allow(dead_code)]
pub struct CancelTestDriveResponse {
    pub deleted_rows: u64,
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
pub struct DealershipService<'session, Session> {
    session: &'session mut Session,
}

#[allow(dead_code)]
impl<'session, Session: DbSession> DealershipService<'session, Session> {
    pub fn new(session: &'session mut Session) -> Self {
        Self { session }
    }

    pub fn verify_schema(&mut self, columns: &[rpcql_mysql::MysqlColumnInfo]) -> RpcResult<()> {
        let mut exec = SessionRef(self.session);
        InventoryClient::new(&mut exec)
            .map_err(|err| Status::internal(err.to_string()))?
            .verify_schema(columns)
            .map_err(|err| Status::failed_precondition(err.to_string()))
    }

    pub fn search_inventory(
        &mut self,
        _ctx: &RpcContext,
        request: SearchInventoryRequest,
    ) -> RpcResult<SearchInventoryResponse> {
        let mut exec = SessionRef(self.session);
        let vehicles = InventoryClient::new(&mut exec)
            .map_err(|err| Status::internal(err.to_string()))?
            .search_inventory(request.filter)
            .map_err(|err| Status::internal(err.to_string()))?;
        Ok(SearchInventoryResponse { vehicles })
    }

    pub fn get_catalog_overview(
        &mut self,
        _ctx: &RpcContext,
        request: GetCatalogOverviewRequest,
    ) -> RpcResult<GetCatalogOverviewResponse> {
        let mut exec = SessionRef(self.session);
        let overview = InventoryClient::new(&mut exec)
            .map_err(|err| Status::internal(err.to_string()))?
            .catalog_overview(request.location_id)
            .map_err(|err| Status::internal(err.to_string()))?;
        Ok(GetCatalogOverviewResponse { overview })
    }

    pub fn get_price_ranked_inventory(
        &mut self,
        _ctx: &RpcContext,
        request: GetPriceRankedInventoryRequest,
    ) -> RpcResult<GetPriceRankedInventoryResponse> {
        let mut exec = SessionRef(self.session);
        let rows = InventoryClient::new(&mut exec)
            .map_err(|err| Status::internal(err.to_string()))?
            .price_ranked_inventory(request.location_id)
            .map_err(|err| Status::internal(err.to_string()))?;
        Ok(GetPriceRankedInventoryResponse { rows })
    }

    pub fn get_vehicle(
        &mut self,
        _ctx: &RpcContext,
        request: GetVehicleRequest,
    ) -> RpcResult<GetVehicleResponse> {
        let mut exec = SessionRef(self.session);
        let vehicle = InventoryClient::new(&mut exec)
            .map_err(|err| Status::internal(err.to_string()))?
            .get_vehicle(request.vehicle_id.clone())
            .map_err(|err| Status::internal(err.to_string()))?
            .ok_or_else(|| Status::not_found(format!("vehicle {} not found", request.vehicle_id)))?;
        Ok(GetVehicleResponse { vehicle })
    }

    pub fn get_location(
        &mut self,
        _ctx: &RpcContext,
        request: GetLocationRequest,
    ) -> RpcResult<GetLocationResponse> {
        let mut exec = SessionRef(self.session);
        let result = ShowroomClient::new(&mut exec)
            .map_err(|err| Status::internal(err.to_string()))?
            .require_location(request.location_id);
        match result {
            Ok(location) => Ok(GetLocationResponse { location }),
            Err(rpcql::showroom::Error::Mysql(rpcql_mysql::MysqlError::Module(message)))
                if message.contains("expected exactly 1 row, got 0") =>
            {
                Err(Status::not_found(format!("location {} not found", request.location_id)))
            }
            Err(err) => Err(Status::internal(err.to_string())),
        }
    }

    pub fn list_locations(
        &mut self,
        _ctx: &RpcContext,
        _request: ListLocationsRequest,
    ) -> RpcResult<ListLocationsResponse> {
        let mut exec = SessionRef(self.session);
        let locations = ShowroomClient::new(&mut exec)
            .map_err(|err| Status::internal(err.to_string()))?
            .list_locations()
            .map_err(|err| Status::internal(err.to_string()))?;
        Ok(ListLocationsResponse { locations })
    }

    pub fn update_vehicle(
        &mut self,
        _ctx: &RpcContext,
        request: UpdateVehicleRequest,
    ) -> RpcResult<UpdateVehicleResponse> {
        let mut exec = SessionRef(self.session);
        let updated_rows = InventoryClient::new(&mut exec)
            .map_err(|err| Status::internal(err.to_string()))?
            .update_vehicle(request.vehicle_id.clone(), request.patch)
            .map_err(|err| Status::internal(err.to_string()))?;
        if updated_rows == 0 {
            return Err(Status::not_found(format!("vehicle {} not found", request.vehicle_id)));
        }
        Ok(UpdateVehicleResponse { updated_rows })
    }

    pub fn import_makes(
        &mut self,
        _ctx: &RpcContext,
        request: ImportMakesRequest,
    ) -> RpcResult<ImportMakesResponse> {
        let mut exec = SessionRef(self.session);
        let inserted_rows = InventoryClient::new(&mut exec)
            .map_err(|err| Status::internal(err.to_string()))?
            .import_makes(request.makes)
            .map_err(|err| Status::internal(err.to_string()))?;
        Ok(ImportMakesResponse { inserted_rows })
    }

    pub fn book_test_drive(
        &mut self,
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

        self.session
            .begin()
            .map_err(|err| Status::internal(err.to_string()))?;
        let outcome = (|| -> RpcResult<BookTestDriveResponse> {
            let locked = self
                .session
                .query(
                    "SELECT 1 FROM vehicles WHERE id = ? AND status = 'available' FOR UPDATE",
                    &[Some(MysqlScalar::Text(request.vehicle_id.clone()))],
                )
                .map_err(|err| Status::internal(err.to_string()))?;
            if locked.is_empty() {
                return Err(Status::failed_precondition(format!(
                    "vehicle {} is not available",
                    request.vehicle_id
                )));
            }

            let mut exec = SessionRef(self.session);
            let mut showroom_client =
                ShowroomClient::new(&mut exec).map_err(|err| Status::internal(err.to_string()))?;
            showroom_client
                .upsert_customer(
                    new_id(),
                    request.customer_name,
                    request.customer_email.clone(),
                    request.customer_phone,
                )
                .map_err(|err| Status::internal(err.to_string()))?;
            let customer_id = showroom_client
                .get_customer_by_email(request.customer_email)
                .map_err(|err| Status::internal(err.to_string()))?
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
                .map_err(|err| Status::internal(err.to_string()))?;
            Ok(BookTestDriveResponse { test_drive_id, customer_id })
        })();

        match outcome {
            Ok(response) => {
                self.session
                    .commit()
                    .map_err(|err| Status::internal(err.to_string()))?;
                Ok(response)
            }
            Err(status) => {
                let _ = self.session.rollback();
                Err(status)
            }
        }
    }

    pub fn cancel_test_drive(
        &mut self,
        _ctx: &RpcContext,
        request: CancelTestDriveRequest,
    ) -> RpcResult<CancelTestDriveResponse> {
        let mut exec = SessionRef(self.session);
        let deleted_rows = ShowroomClient::new(&mut exec)
            .map_err(|err| Status::internal(err.to_string()))?
            .delete_test_drive(request.test_drive_id.clone())
            .map_err(|err| Status::internal(err.to_string()))?;
        if deleted_rows == 0 {
            return Err(Status::not_found(format!(
                "test drive {} not found",
                request.test_drive_id
            )));
        }
        Ok(CancelTestDriveResponse { deleted_rows })
    }

    pub fn record_sale(
        &mut self,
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

        self.session
            .begin()
            .map_err(|err| Status::internal(err.to_string()))?;
        let outcome = (|| -> RpcResult<RecordSaleResponse> {
            let updated = {
                let mut exec = SessionRef(self.session);
                InventoryClient::new(&mut exec)
                    .map_err(|err| Status::internal(err.to_string()))?
                    .mark_vehicle_sold(request.vehicle_id.clone())
                    .map_err(|err| Status::internal(err.to_string()))?
            };
            if updated == 0 {
                return Err(Status::failed_precondition(format!(
                    "vehicle {} is not available for sale",
                    request.vehicle_id
                )));
            }

            let (cancelled_test_drives, customer_id) = {
                let mut exec = SessionRef(self.session);
                let mut showroom_client = ShowroomClient::new(&mut exec)
                    .map_err(|err| Status::internal(err.to_string()))?;
                let cancelled = showroom_client
                    .cancel_scheduled_test_drives(request.vehicle_id.clone())
                    .map_err(|err| Status::internal(err.to_string()))?;
                showroom_client
                    .upsert_customer(
                        new_id(),
                        request.customer_name,
                        request.customer_email.clone(),
                        None,
                    )
                    .map_err(|err| Status::internal(err.to_string()))?;
                let customer_id = showroom_client
                    .get_customer_by_email(request.customer_email)
                    .map_err(|err| Status::internal(err.to_string()))?
                    .ok_or_else(|| Status::internal("customer not found after upsert"))?
                    .id;
                (cancelled, customer_id)
            };

            let sale_id = new_id();
            {
                let mut exec = SessionRef(self.session);
                SalesClient::new(&mut exec)
                    .map_err(|err| Status::internal(err.to_string()))?
                    .record_sale(
                        sale_id.clone(),
                        request.vehicle_id,
                        customer_id.clone(),
                        request.salesperson_id,
                        request.sale_price_cents,
                    )
                    .map_err(|err| Status::internal(err.to_string()))?;
            }

            Ok(RecordSaleResponse { sale_id, customer_id, cancelled_test_drives })
        })();

        match outcome {
            Ok(response) => {
                self.session
                    .commit()
                    .map_err(|err| Status::internal(err.to_string()))?;
                Ok(response)
            }
            Err(status) => {
                let _ = self.session.rollback();
                Err(status)
            }
        }
    }

    pub fn get_sales_dashboard(
        &mut self,
        _ctx: &RpcContext,
        request: GetSalesDashboardRequest,
    ) -> RpcResult<GetSalesDashboardResponse> {
        if request.recent_limit <= 0 {
            return Err(Status::invalid_argument("recent_limit must be positive"));
        }
        let mut exec = SessionRef(self.session);
        let mut sales_client =
            SalesClient::new(&mut exec).map_err(|err| Status::internal(err.to_string()))?;
        let leaderboard = sales_client
            .salesperson_leaderboard(request.location_id, request.active_only, request.sort)
            .map_err(|err| Status::internal(err.to_string()))?;
        let recent_sales = sales_client
            .recent_sales(request.recent_limit)
            .map_err(|err| Status::internal(err.to_string()))?;
        Ok(GetSalesDashboardResponse { leaderboard, recent_sales })
    }
}

#[allow(dead_code)]
pub fn run_demo<Session: DbSession>(service: &mut DealershipService<'_, Session>) {
    let camry_id = "00000000-0000-4000-8000-000000000101";
    let civic_id = "00000000-0000-4000-8000-000000000103";
    let rivian_id = "00000000-0000-4000-8000-000000000105";
    let sold_id = "00000000-0000-4000-8000-000000000106";
    let missing_id = "00000000-0000-4000-8000-000000000999";

    call_rpc(
        "req-01",
        "ListLocations",
        |ctx| service.list_locations(ctx, ListLocationsRequest {}),
        |resp| {
            let names: Vec<String> = resp
                .locations
                .iter()
                .map(|loc| format!("{} ({} avail)", loc.name, loc.available_vehicles))
                .collect();
            names.join(", ")
        },
    );

    call_rpc(
        "req-02",
        "GetLocation(1)",
        |ctx| service.get_location(ctx, GetLocationRequest { location_id: 1 }),
        |resp| format!("{} — {}, {}", resp.location.name, resp.location.city, resp.location.state),
    );

    call_rpc(
        "req-03",
        "GetLocation(999)",
        |ctx| service.get_location(ctx, GetLocationRequest { location_id: 999 }),
        |resp| resp.location.name.clone(),
    );

    call_rpc(
        "req-04",
        "GetCatalogOverview",
        |ctx| service.get_catalog_overview(ctx, GetCatalogOverviewRequest { location_id: None }),
        |resp| {
            let featured = resp
                .overview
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
                resp.overview.makes.len(),
                resp.overview.body_styles.len()
            )
        },
    );

    call_rpc(
        "req-05",
        "GetPriceRankedInventory",
        |ctx| {
            service.get_price_ranked_inventory(
                ctx,
                GetPriceRankedInventoryRequest { location_id: None },
            )
        },
        |resp| {
            let summary: Vec<String> = resp
                .rows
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
        },
    );

    call_rpc(
        "req-06",
        "SearchInventory(hybrid)",
        |ctx| {
            service.search_inventory(
                ctx,
                SearchInventoryRequest {
                    filter: InventoryFilter {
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
                },
            )
        },
        |resp| {
            let labels: Vec<String> = resp
                .vehicles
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
            format!("{} match(es): {}", resp.vehicles.len(), labels.join(", "))
        },
    );

    call_rpc(
        "req-07",
        "GetVehicle(hit)",
        |ctx| service.get_vehicle(ctx, GetVehicleRequest { vehicle_id: camry_id.to_string() }),
        |resp| {
            format!(
                "{} {} {} ({}, {})",
                resp.vehicle.year,
                resp.vehicle.make,
                resp.vehicle.model,
                resp.vehicle.status,
                format_dollars(resp.vehicle.price_cents)
            )
        },
    );

    call_rpc(
        "req-08",
        "GetVehicle(miss)",
        |ctx| service.get_vehicle(ctx, GetVehicleRequest { vehicle_id: missing_id.to_string() }),
        |resp| resp.vehicle.model.clone(),
    );

    call_rpc(
        "req-09",
        "ImportMakes",
        |ctx| {
            service.import_makes(
                ctx,
                ImportMakesRequest {
                    makes: vec![
                        NewMake { id: 100, name: "Lucid".to_string(), country: "USA".to_string() },
                        NewMake { id: 101, name: "Toyota".to_string(), country: "Japan".to_string() },
                    ],
                },
            )
        },
        |resp| format!("inserted {} row(s) (duplicate ignored)", resp.inserted_rows),
    );

    call_rpc(
        "req-10",
        "UpdateVehicle(hit)",
        |ctx| {
            service.update_vehicle(
                ctx,
                UpdateVehicleRequest {
                    vehicle_id: civic_id.to_string(),
                    patch: VehiclePatch {
                        price_cents: Patch::Set(2_140_000),
                        mileage: Patch::Keep,
                        featured: Patch::Keep,
                        notes: Patch::Set(Some("Freshly detailed.".to_string())),
                    },
                },
            )
        },
        |resp| format!("updated {} row(s)", resp.updated_rows),
    );

    call_rpc(
        "req-11",
        "UpdateVehicle(miss)",
        |ctx| {
            service.update_vehicle(
                ctx,
                UpdateVehicleRequest {
                    vehicle_id: missing_id.to_string(),
                    patch: VehiclePatch {
                        price_cents: Patch::Keep,
                        mileage: Patch::Keep,
                        featured: Patch::Keep,
                        notes: Patch::Keep,
                    },
                },
            )
        },
        |resp| format!("updated {} row(s)", resp.updated_rows),
    );

    let booked = call_rpc(
        "req-12",
        "BookTestDrive",
        |ctx| {
            service.book_test_drive(
                ctx,
                BookTestDriveRequest {
                    vehicle_id: camry_id.to_string(),
                    customer_name: "Samira Chen".to_string(),
                    customer_email: "samira@example.com".to_string(),
                    customer_phone: Some("503-555-0177".to_string()),
                    salesperson_id: Some(1),
                    scheduled_for: "2026-04-10T15:00:00Z".to_string(),
                },
            )
        },
        |resp| format!("test_drive_id={}, customer_id={}", resp.test_drive_id, resp.customer_id),
    );

    if let Some(booking) = booked {
        call_rpc(
            "req-13",
            "CancelTestDrive(hit)",
            |ctx| {
                service.cancel_test_drive(
                    ctx,
                    CancelTestDriveRequest { test_drive_id: booking.test_drive_id.clone() },
                )
            },
            |resp| format!("deleted {} row(s)", resp.deleted_rows),
        );

        call_rpc(
            "req-14",
            "CancelTestDrive(miss)",
            |ctx| {
                service.cancel_test_drive(
                    ctx,
                    CancelTestDriveRequest { test_drive_id: booking.test_drive_id.clone() },
                )
            },
            |resp| format!("deleted {} row(s)", resp.deleted_rows),
        );
    }

    call_rpc(
        "req-15",
        "RecordSale(available)",
        |ctx| {
            service.record_sale(
                ctx,
                RecordSaleRequest {
                    vehicle_id: rivian_id.to_string(),
                    customer_name: "Alex Rivera".to_string(),
                    customer_email: "alex@example.com".to_string(),
                    salesperson_id: 2,
                    sale_price_cents: 7_850_000,
                },
            )
        },
        |resp| {
            format!(
                "sale_id={}, customer_id={}, cancelled_test_drives={}",
                resp.sale_id, resp.customer_id, resp.cancelled_test_drives
            )
        },
    );

    call_rpc(
        "req-16",
        "RecordSale(already_sold)",
        |ctx| {
            service.record_sale(
                ctx,
                RecordSaleRequest {
                    vehicle_id: sold_id.to_string(),
                    customer_name: "Alex Rivera".to_string(),
                    customer_email: "alex@example.com".to_string(),
                    salesperson_id: 2,
                    sale_price_cents: 1_950_000,
                },
            )
        },
        |resp| resp.sale_id.clone(),
    );

    call_rpc(
        "req-17",
        "GetSalesDashboard",
        |ctx| {
            service.get_sales_dashboard(
                ctx,
                GetSalesDashboardRequest {
                    location_id: None,
                    active_only: true,
                    sort: LeaderboardSort::RevenueDesc,
                    recent_limit: 5,
                },
            )
        },
        |resp| {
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
        },
    );
}

fn main() -> ExitCode {
    let setup = env::args().any(|arg| arg == "--setup");
    let database_url = env::var("DATABASE_URL")
        .unwrap_or_else(|_| "mysql://root@127.0.0.1:3306/car_dealership".to_string());
    eprintln!(
        "This example is driver-agnostic so it compiles without fetching an external MySQL crate.\n\
         Implement `DbSession` for your preferred driver (e.g. `mysql::Conn`), call `service.verify_schema(...)`,\n\
         and run `run_demo(&mut DealershipService::new(&mut session))` (see README.md).\n\
         Configured DATABASE_URL={database_url} (setup={setup})."
    );
    ExitCode::FAILURE
}
