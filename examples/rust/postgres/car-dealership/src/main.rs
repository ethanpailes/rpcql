mod rpc;
mod rpcql;

use rpc::{RpcContext, RpcResult, Status, call_rpc};
use rpcql::inventory::{
    CatalogOverview, GetVehicleRow, InventoryClient, InventoryFilter, InventorySort, NewMake,
    Patch, PriceRankedInventoryRow, SearchInventoryRow, UpdateVehicleRow, VehiclePatch,
};
use rpcql::sales::{LeaderboardSort, RecentSalesRow, SalesClient, SalespersonLeaderboardRow};
use rpcql::showroom::{ListLocationsRow, RequireLocationRow, ShowroomClient};
use std::env;
use tokio_postgres::NoTls;
use uuid::Uuid;

const SCHEMA_SQL: &str = include_str!("../schema.sql");
const SEED_SQL: &str = include_str!("../seed.sql");
const QUERIES_SQL: &str = include_str!("../rpcql/sql/queries.sql");

fn format_dollars(cents: i64) -> String {
    format!("${}.{:02}", cents / 100, (cents % 100).abs())
}

pub struct SearchInventoryRequest {
    pub filter: InventoryFilter,
}

pub struct SearchInventoryResponse {
    pub vehicles: Vec<SearchInventoryRow>,
}

pub struct GetCatalogOverviewRequest {
    pub location_id: Option<i64>,
}

pub struct GetCatalogOverviewResponse {
    pub overview: CatalogOverview,
}

pub struct GetPriceRankedInventoryRequest {
    pub location_id: Option<i64>,
}

pub struct GetPriceRankedInventoryResponse {
    pub rows: Vec<PriceRankedInventoryRow>,
}

pub struct GetVehicleRequest {
    pub vehicle_id: Uuid,
}

pub struct GetVehicleResponse {
    pub vehicle: GetVehicleRow,
}

pub struct GetLocationRequest {
    pub location_id: i64,
}

pub struct GetLocationResponse {
    pub location: RequireLocationRow,
}

pub struct ListLocationsRequest {}

pub struct ListLocationsResponse {
    pub locations: Vec<ListLocationsRow>,
}

pub struct UpdateVehicleRequest {
    pub vehicle_id: Uuid,
    pub patch: VehiclePatch,
}

pub struct UpdateVehicleResponse {
    pub vehicle: UpdateVehicleRow,
}

pub struct ImportMakesRequest {
    pub makes: Vec<NewMake>,
}

pub struct ImportMakesResponse {
    pub inserted_rows: i64,
}

pub struct BookTestDriveRequest {
    pub vehicle_id: Uuid,
    pub customer_name: String,
    pub customer_email: String,
    pub customer_phone: Option<String>,
    pub salesperson_id: Option<i64>,
    pub scheduled_for: String,
}

pub struct BookTestDriveResponse {
    pub test_drive_id: Uuid,
    pub customer_id: Uuid,
}

pub struct CancelTestDriveRequest {
    pub test_drive_id: Uuid,
}

pub struct CancelTestDriveResponse {
    pub deleted_rows: i64,
}

pub struct RecordSaleRequest {
    pub vehicle_id: Uuid,
    pub customer_name: String,
    pub customer_email: String,
    pub salesperson_id: i64,
    pub sale_price_cents: i64,
}

pub struct RecordSaleResponse {
    pub sale_id: Uuid,
    pub customer_id: Uuid,
    pub cancelled_test_drives: i64,
}

pub struct GetSalesDashboardRequest {
    pub location_id: Option<i64>,
    pub active_only: bool,
    pub sort: LeaderboardSort,
    pub recent_limit: i64,
}

pub struct GetSalesDashboardResponse {
    pub leaderboard: Vec<SalespersonLeaderboardRow>,
    pub recent_sales: Vec<RecentSalesRow>,
}

pub struct DealershipService<'client> {
    client: &'client mut tokio_postgres::Client,
}

impl<'client> DealershipService<'client> {
    pub fn new(client: &'client mut tokio_postgres::Client) -> Self {
        Self { client }
    }

    pub async fn search_inventory(
        &self,
        _ctx: &RpcContext,
        request: SearchInventoryRequest,
    ) -> RpcResult<SearchInventoryResponse> {
        let vehicles = InventoryClient::new(self.client)
            .search_inventory(request.filter)
            .await
            .map_err(|err| Status::internal(err.to_string()))?;
        Ok(SearchInventoryResponse { vehicles })
    }

    pub async fn get_catalog_overview(
        &self,
        _ctx: &RpcContext,
        request: GetCatalogOverviewRequest,
    ) -> RpcResult<GetCatalogOverviewResponse> {
        let overview = InventoryClient::new(self.client)
            .catalog_overview(request.location_id)
            .await
            .map_err(|err| Status::internal(err.to_string()))?;
        Ok(GetCatalogOverviewResponse { overview })
    }

    pub async fn get_price_ranked_inventory(
        &self,
        _ctx: &RpcContext,
        request: GetPriceRankedInventoryRequest,
    ) -> RpcResult<GetPriceRankedInventoryResponse> {
        let rows = InventoryClient::new(self.client)
            .price_ranked_inventory(request.location_id)
            .await
            .map_err(|err| Status::internal(err.to_string()))?;
        Ok(GetPriceRankedInventoryResponse { rows })
    }

    pub async fn get_vehicle(
        &self,
        _ctx: &RpcContext,
        request: GetVehicleRequest,
    ) -> RpcResult<GetVehicleResponse> {
        let vehicle = InventoryClient::new(self.client)
            .get_vehicle(request.vehicle_id)
            .await
            .map_err(|err| Status::internal(err.to_string()))?
            .ok_or_else(|| Status::not_found(format!("vehicle {} not found", request.vehicle_id)))?;
        Ok(GetVehicleResponse { vehicle })
    }

    pub async fn get_location(
        &self,
        _ctx: &RpcContext,
        request: GetLocationRequest,
    ) -> RpcResult<GetLocationResponse> {
        match ShowroomClient::new(self.client)
            .require_location(request.location_id)
            .await
        {
            Ok(location) => Ok(GetLocationResponse { location }),
            Err(rpcql::showroom::Error::Db(err))
                if err
                    .as_db_error()
                    .is_some_and(|db_err| db_err.message().contains("expected exactly 1 row, got 0")) =>
            {
                Err(Status::not_found(format!("location {} not found", request.location_id)))
            }
            Err(err) => Err(Status::internal(err.to_string())),
        }
    }

    pub async fn list_locations(
        &self,
        _ctx: &RpcContext,
        _request: ListLocationsRequest,
    ) -> RpcResult<ListLocationsResponse> {
        let locations = ShowroomClient::new(self.client)
            .list_locations()
            .await
            .map_err(|err| Status::internal(err.to_string()))?;
        Ok(ListLocationsResponse { locations })
    }

    pub async fn update_vehicle(
        &self,
        _ctx: &RpcContext,
        request: UpdateVehicleRequest,
    ) -> RpcResult<UpdateVehicleResponse> {
        let mut rows = InventoryClient::new(self.client)
            .update_vehicle(request.vehicle_id, request.patch)
            .await
            .map_err(|err| Status::internal(err.to_string()))?;
        let vehicle = rows
            .pop()
            .ok_or_else(|| Status::not_found(format!("vehicle {} not found", request.vehicle_id)))?;
        Ok(UpdateVehicleResponse { vehicle })
    }

    pub async fn import_makes(
        &self,
        _ctx: &RpcContext,
        request: ImportMakesRequest,
    ) -> RpcResult<ImportMakesResponse> {
        let inserted_rows = InventoryClient::new(self.client)
            .import_makes(request.makes)
            .await
            .map_err(|err| Status::internal(err.to_string()))?;
        Ok(ImportMakesResponse { inserted_rows })
    }

    pub async fn book_test_drive(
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

        let tx = self
            .client
            .transaction()
            .await
            .map_err(|err| Status::internal(err.to_string()))?;

        let available = tx
            .query_opt(
                "SELECT 1 FROM vehicles WHERE id = $1 AND status = 'available' FOR UPDATE",
                &[&request.vehicle_id],
            )
            .await
            .map_err(|err| Status::internal(err.to_string()))?;
        if available.is_none() {
            return Err(Status::failed_precondition(format!(
                "vehicle {} is not available",
                request.vehicle_id
            )));
        }

        let showroom_client = ShowroomClient::new(&tx);
        let mut customer_rows = showroom_client
            .upsert_customer(
                Uuid::new_v4(),
                request.customer_name,
                request.customer_email,
                request.customer_phone,
            )
            .await
            .map_err(|err| Status::internal(err.to_string()))?;
        let customer_id = customer_rows
            .pop()
            .ok_or_else(|| Status::internal("upsert_customer returned no row"))?
            .id;

        let test_drive_id = Uuid::new_v4();
        showroom_client
            .insert_test_drive(
                test_drive_id,
                request.vehicle_id,
                customer_id,
                request.salesperson_id,
                request.scheduled_for,
            )
            .await
            .map_err(|err| Status::internal(err.to_string()))?;

        tx.commit().await.map_err(|err| Status::internal(err.to_string()))?;
        Ok(BookTestDriveResponse { test_drive_id, customer_id })
    }

    pub async fn cancel_test_drive(
        &self,
        _ctx: &RpcContext,
        request: CancelTestDriveRequest,
    ) -> RpcResult<CancelTestDriveResponse> {
        let deleted_rows = ShowroomClient::new(self.client)
            .delete_test_drive(request.test_drive_id)
            .await
            .map_err(|err| Status::internal(err.to_string()))?;
        if deleted_rows == 0 {
            return Err(Status::not_found(format!(
                "test drive {} not found",
                request.test_drive_id
            )));
        }
        Ok(CancelTestDriveResponse { deleted_rows })
    }

    pub async fn record_sale(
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

        let tx = self
            .client
            .transaction()
            .await
            .map_err(|err| Status::internal(err.to_string()))?;

        let updated = InventoryClient::new(&tx)
            .mark_vehicle_sold(request.vehicle_id)
            .await
            .map_err(|err| Status::internal(err.to_string()))?;
        if updated == 0 {
            return Err(Status::failed_precondition(format!(
                "vehicle {} is not available for sale",
                request.vehicle_id
            )));
        }

        let showroom_client = ShowroomClient::new(&tx);
        let cancelled_test_drives = showroom_client
            .cancel_scheduled_test_drives(request.vehicle_id)
            .await
            .map_err(|err| Status::internal(err.to_string()))?;

        let mut customer_rows = showroom_client
            .upsert_customer(Uuid::new_v4(), request.customer_name, request.customer_email, None)
            .await
            .map_err(|err| Status::internal(err.to_string()))?;
        let customer_id = customer_rows
            .pop()
            .ok_or_else(|| Status::internal("upsert_customer returned no row"))?
            .id;

        let mut sale_rows = SalesClient::new(&tx)
            .record_sale(
                Uuid::new_v4(),
                request.vehicle_id,
                customer_id,
                request.salesperson_id,
                request.sale_price_cents,
            )
            .await
            .map_err(|err| Status::internal(err.to_string()))?;
        let sale_id = sale_rows
            .pop()
            .ok_or_else(|| Status::internal("record_sale returned no row"))?
            .id;

        tx.commit().await.map_err(|err| Status::internal(err.to_string()))?;
        Ok(RecordSaleResponse { sale_id, customer_id, cancelled_test_drives })
    }

    pub async fn get_sales_dashboard(
        &self,
        _ctx: &RpcContext,
        request: GetSalesDashboardRequest,
    ) -> RpcResult<GetSalesDashboardResponse> {
        if request.recent_limit <= 0 {
            return Err(Status::invalid_argument("recent_limit must be positive"));
        }
        let sales_client = SalesClient::new(self.client);
        let leaderboard = sales_client
            .salesperson_leaderboard(request.location_id, request.active_only, request.sort)
            .await
            .map_err(|err| Status::internal(err.to_string()))?;
        let recent_sales = sales_client
            .recent_sales(request.recent_limit)
            .await
            .map_err(|err| Status::internal(err.to_string()))?;
        Ok(GetSalesDashboardResponse { leaderboard, recent_sales })
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?;
    runtime.block_on(run())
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
        client.batch_execute(QUERIES_SQL).await?;
    }

    let mut service = DealershipService::new(&mut client);
    let camry_id = Uuid::parse_str("00000000-0000-4000-8000-000000000101")?;
    let civic_id = Uuid::parse_str("00000000-0000-4000-8000-000000000103")?;
    let rivian_id = Uuid::parse_str("00000000-0000-4000-8000-000000000105")?;
    let sold_id = Uuid::parse_str("00000000-0000-4000-8000-000000000106")?;
    let missing_id = Uuid::parse_str("00000000-0000-4000-8000-000000000999")?;

    let ctx = RpcContext::new("req-01");
    call_rpc(
        &ctx,
        "ListLocations",
        service.list_locations(&ctx, ListLocationsRequest {}),
        |resp| {
            let names: Vec<String> = resp
                .locations
                .iter()
                .map(|loc| format!("{} ({} avail)", loc.name, loc.available_vehicles))
                .collect();
            names.join(", ")
        },
    )
    .await;

    let ctx = RpcContext::new("req-02");
    call_rpc(
        &ctx,
        "GetLocation(1)",
        service.get_location(&ctx, GetLocationRequest { location_id: 1 }),
        |resp| format!("{} — {}, {}", resp.location.name, resp.location.city, resp.location.state),
    )
    .await;

    let ctx = RpcContext::new("req-03");
    call_rpc(
        &ctx,
        "GetLocation(999)",
        service.get_location(&ctx, GetLocationRequest { location_id: 999 }),
        |resp| resp.location.name.clone(),
    )
    .await;

    let ctx = RpcContext::new("req-04");
    call_rpc(
        &ctx,
        "GetCatalogOverview",
        service.get_catalog_overview(&ctx, GetCatalogOverviewRequest { location_id: None }),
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
    )
    .await;

    let ctx = RpcContext::new("req-05");
    call_rpc(
        &ctx,
        "GetPriceRankedInventory",
        service.get_price_ranked_inventory(
            &ctx,
            GetPriceRankedInventoryRequest { location_id: None },
        ),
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
    )
    .await;

    let ctx = RpcContext::new("req-06");
    call_rpc(
        &ctx,
        "SearchInventory(hybrid)",
        service.search_inventory(
            &ctx,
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
        ),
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
    )
    .await;

    let ctx = RpcContext::new("req-07");
    call_rpc(
        &ctx,
        "GetVehicle(hit)",
        service.get_vehicle(&ctx, GetVehicleRequest { vehicle_id: camry_id }),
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
    )
    .await;

    let ctx = RpcContext::new("req-08");
    call_rpc(
        &ctx,
        "GetVehicle(miss)",
        service.get_vehicle(&ctx, GetVehicleRequest { vehicle_id: missing_id }),
        |resp| resp.vehicle.model.clone(),
    )
    .await;

    let ctx = RpcContext::new("req-09");
    call_rpc(
        &ctx,
        "ImportMakes",
        service.import_makes(
            &ctx,
            ImportMakesRequest {
                makes: vec![
                    NewMake { id: 100, name: "Lucid".to_string(), country: "USA".to_string() },
                    NewMake { id: 101, name: "Toyota".to_string(), country: "Japan".to_string() },
                ],
            },
        ),
        |resp| format!("inserted {} row(s) (duplicate ignored)", resp.inserted_rows),
    )
    .await;

    let ctx = RpcContext::new("req-10");
    call_rpc(
        &ctx,
        "UpdateVehicle(hit)",
        service.update_vehicle(
            &ctx,
            UpdateVehicleRequest {
                vehicle_id: civic_id,
                patch: VehiclePatch {
                    price_cents: Patch::Set(2_140_000),
                    mileage: Patch::Keep,
                    featured: Patch::Keep,
                    notes: Patch::Set(Some("Freshly detailed.".to_string())),
                },
            },
        ),
        |resp| {
            format!(
                "price={}, notes={}",
                format_dollars(resp.vehicle.price_cents),
                resp.vehicle.notes.as_deref().unwrap_or("none")
            )
        },
    )
    .await;

    let ctx = RpcContext::new("req-11");
    call_rpc(
        &ctx,
        "UpdateVehicle(miss)",
        service.update_vehicle(
            &ctx,
            UpdateVehicleRequest {
                vehicle_id: missing_id,
                patch: VehiclePatch {
                    price_cents: Patch::Keep,
                    mileage: Patch::Keep,
                    featured: Patch::Keep,
                    notes: Patch::Keep,
                },
            },
        ),
        |resp| resp.vehicle.id.to_string(),
    )
    .await;

    let ctx = RpcContext::new("req-12");
    let booked = call_rpc(
        &ctx,
        "BookTestDrive",
        service.book_test_drive(
            &ctx,
            BookTestDriveRequest {
                vehicle_id: camry_id,
                customer_name: "Samira Chen".to_string(),
                customer_email: "samira@example.com".to_string(),
                customer_phone: Some("503-555-0177".to_string()),
                salesperson_id: Some(1),
                scheduled_for: "2026-04-10T15:00:00Z".to_string(),
            },
        ),
        |resp| format!("test_drive_id={}, customer_id={}", resp.test_drive_id, resp.customer_id),
    )
    .await;

    if let Some(booking) = booked {
        let ctx = RpcContext::new("req-13");
        call_rpc(
            &ctx,
            "CancelTestDrive(hit)",
            service.cancel_test_drive(
                &ctx,
                CancelTestDriveRequest { test_drive_id: booking.test_drive_id },
            ),
            |resp| format!("deleted {} row(s)", resp.deleted_rows),
        )
        .await;

        let ctx = RpcContext::new("req-14");
        call_rpc(
            &ctx,
            "CancelTestDrive(miss)",
            service.cancel_test_drive(
                &ctx,
                CancelTestDriveRequest { test_drive_id: booking.test_drive_id },
            ),
            |resp| format!("deleted {} row(s)", resp.deleted_rows),
        )
        .await;
    }

    let ctx = RpcContext::new("req-15");
    call_rpc(
        &ctx,
        "RecordSale(available)",
        service.record_sale(
            &ctx,
            RecordSaleRequest {
                vehicle_id: rivian_id,
                customer_name: "Alex Rivera".to_string(),
                customer_email: "alex@example.com".to_string(),
                salesperson_id: 2,
                sale_price_cents: 7_850_000,
            },
        ),
        |resp| {
            format!(
                "sale_id={}, customer_id={}, cancelled_test_drives={}",
                resp.sale_id, resp.customer_id, resp.cancelled_test_drives
            )
        },
    )
    .await;

    let ctx = RpcContext::new("req-16");
    call_rpc(
        &ctx,
        "RecordSale(already_sold)",
        service.record_sale(
            &ctx,
            RecordSaleRequest {
                vehicle_id: sold_id,
                customer_name: "Alex Rivera".to_string(),
                customer_email: "alex@example.com".to_string(),
                salesperson_id: 2,
                sale_price_cents: 1_950_000,
            },
        ),
        |resp| resp.sale_id.to_string(),
    )
    .await;

    let ctx = RpcContext::new("req-17");
    call_rpc(
        &ctx,
        "GetSalesDashboard",
        service.get_sales_dashboard(
            &ctx,
            GetSalesDashboardRequest {
                location_id: None,
                active_only: true,
                sort: LeaderboardSort::RevenueDesc,
                recent_limit: 5,
            },
        ),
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
    )
    .await;

    Ok(())
}
