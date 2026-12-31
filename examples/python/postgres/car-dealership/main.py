"""Car dealership backend RPC microservice example backed by PostgreSQL and psycopg."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
import os
from pathlib import Path
import sys
import uuid

import psycopg
from rpc import RpcContext, RpcError, RpcServer, StatusCode
from rpcql.inventory import (
    CatalogOverview,
    GetVehicleRow,
    InventoryClient,
    InventoryFilter,
    InventorySort,
    NewMake,
    PatchKeep,
    PatchSet,
    PriceRankedInventoryRow,
    SearchInventoryRow,
    UpdateVehicleRow,
    VehiclePatch,
)
from rpcql.sales import (
    LeaderboardSort,
    RecentSalesRow,
    SalesClient,
    SalespersonLeaderboardRow,
)
from rpcql.showroom import ListLocationsRow, RequireLocationRow, ShowroomClient

BASE_DIR = Path(__file__).resolve().parent


@dataclass(frozen=True)
class UpdateVehicleRequest:
    vehicle_id: str
    patch: VehiclePatch


@dataclass(frozen=True)
class BookTestDriveRequest:
    vehicle_id: str
    customer_name: str
    customer_email: str
    customer_phone: str | None
    scheduled_for: str
    salesperson_id: int | None = None


@dataclass(frozen=True)
class BookTestDriveResponse:
    test_drive_id: str
    customer_id: str


@dataclass(frozen=True)
class RecordSaleRequest:
    vehicle_id: str
    buyer_name: str
    buyer_email: str
    salesperson_id: int
    sale_price_cents: int


@dataclass(frozen=True)
class RecordSaleResponse:
    sale_id: str
    customer_id: str
    cancelled_test_drives: int


@dataclass(frozen=True)
class GetSalesDashboardRequest:
    location_id: int | None = None
    active_only: bool = True
    sort: LeaderboardSort = LeaderboardSort.REVENUE_DESC
    recent_limit: int = 10


@dataclass(frozen=True)
class GetSalesDashboardResponse:
    leaderboard: list[SalespersonLeaderboardRow]
    recent_sales: list[RecentSalesRow]


def build_server(conn: psycopg.Connection) -> RpcServer:
    inventory_client = InventoryClient(conn)
    sales_client = SalesClient(conn)
    showroom_client = ShowroomClient(conn)
    server = RpcServer()

    @server.handler("SearchInventory")
    def search_inventory(
        context: RpcContext, inventory_filter: InventoryFilter
    ) -> list[SearchInventoryRow]:
        return inventory_client.search_inventory(inventory_filter)

    @server.handler("GetCatalogOverview")
    def get_catalog_overview(
        context: RpcContext, location_id: int | None
    ) -> CatalogOverview:
        return inventory_client.catalog_overview(location_id)

    @server.handler("GetPriceRankedInventory")
    def get_price_ranked_inventory(
        context: RpcContext, location_id: int | None
    ) -> list[PriceRankedInventoryRow]:
        return inventory_client.price_ranked_inventory(location_id)

    @server.handler("GetVehicle")
    def get_vehicle(context: RpcContext, vehicle_id: str) -> GetVehicleRow:
        vehicle = inventory_client.get_vehicle(vehicle_id)
        if vehicle is None:
            raise RpcError(StatusCode.NOT_FOUND, f"vehicle {vehicle_id} not found")
        return vehicle

    @server.handler("GetLocation")
    def get_location(context: RpcContext, location_id: int) -> RequireLocationRow:
        try:
            return showroom_client.require_location(location_id)
        except (psycopg.Error, RuntimeError) as error:
            message = str(error)
            if "expected exactly 1 row, got 0" in message or "returned no row" in message:
                raise RpcError(
                    StatusCode.NOT_FOUND, f"location {location_id} not found"
                ) from error
            raise

    @server.handler("ListLocations")
    def list_locations(context: RpcContext, request: None) -> list[ListLocationsRow]:
        return showroom_client.list_locations()

    @server.handler("UpdateVehicle")
    def update_vehicle(
        context: RpcContext, request: UpdateVehicleRequest
    ) -> UpdateVehicleRow:
        updated_rows = inventory_client.update_vehicle(
            request.vehicle_id, request.patch
        )
        if not updated_rows:
            raise RpcError(
                StatusCode.NOT_FOUND, f"vehicle {request.vehicle_id} not found"
            )
        return updated_rows[0]

    @server.handler("ImportMakes")
    def import_makes(context: RpcContext, makes: list[NewMake]) -> int:
        return inventory_client.import_makes(makes)

    @server.handler("BookTestDrive")
    def book_test_drive(
        context: RpcContext, request: BookTestDriveRequest
    ) -> BookTestDriveResponse:
        if not request.customer_email.strip():
            raise RpcError(StatusCode.INVALID_ARGUMENT, "customer_email is required")

        with conn.transaction():
            with conn.cursor() as cursor:
                cursor.execute(
                    "SELECT 1 FROM vehicles WHERE id = %s::uuid AND status = 'available' FOR UPDATE",
                    (request.vehicle_id,),
                )
                if cursor.fetchone() is None:
                    raise RpcError(
                        StatusCode.FAILED_PRECONDITION,
                        f"vehicle {request.vehicle_id} is not available",
                    )
            upserted = showroom_client.upsert_customer(
                str(uuid.uuid4()),
                request.customer_name,
                request.customer_email,
                request.customer_phone,
            )
            customer_id = upserted[0].id
            test_drive_id = str(uuid.uuid4())
            showroom_client.insert_test_drive(
                test_drive_id,
                request.vehicle_id,
                customer_id,
                request.salesperson_id,
                request.scheduled_for,
            )
        return BookTestDriveResponse(
            test_drive_id=test_drive_id, customer_id=customer_id
        )

    @server.handler("CancelTestDrive")
    def cancel_test_drive(context: RpcContext, test_drive_id: str) -> int:
        deleted_count = showroom_client.delete_test_drive(test_drive_id)
        if deleted_count == 0:
            raise RpcError(
                StatusCode.NOT_FOUND, f"test drive {test_drive_id} not found"
            )
        return deleted_count

    @server.handler("RecordSale")
    def record_sale(
        context: RpcContext, request: RecordSaleRequest
    ) -> RecordSaleResponse:
        if request.sale_price_cents <= 0:
            raise RpcError(
                StatusCode.INVALID_ARGUMENT, "sale_price_cents must be positive"
            )

        with conn.transaction():
            updated_count = inventory_client.mark_vehicle_sold(request.vehicle_id)
            if updated_count == 0:
                raise RpcError(
                    StatusCode.FAILED_PRECONDITION,
                    f"vehicle {request.vehicle_id} is not available for sale",
                )
            cancelled_count = showroom_client.cancel_scheduled_test_drives(
                request.vehicle_id
            )
            upserted = showroom_client.upsert_customer(
                str(uuid.uuid4()),
                request.buyer_name,
                request.buyer_email,
                None,
            )
            customer_id = upserted[0].id
            recorded = sales_client.record_sale(
                str(uuid.uuid4()),
                request.vehicle_id,
                customer_id,
                request.salesperson_id,
                request.sale_price_cents,
            )
        return RecordSaleResponse(
            sale_id=recorded[0].id,
            customer_id=customer_id,
            cancelled_test_drives=cancelled_count,
        )

    @server.handler("GetSalesDashboard")
    def get_sales_dashboard(
        context: RpcContext, request: GetSalesDashboardRequest
    ) -> GetSalesDashboardResponse:
        leaderboard = sales_client.salesperson_leaderboard(
            request.location_id, request.active_only, request.sort
        )
        recent_sales = sales_client.recent_sales(request.recent_limit)
        return GetSalesDashboardResponse(
            leaderboard=leaderboard, recent_sales=recent_sales
        )

    return server


def format_dollars(cents: int) -> str:
    sign = "-" if cents < 0 else ""
    whole, remainder = divmod(abs(cents), 100)
    return f"{sign}${whole:,}.{remainder:02d}"


def format_optional_dollars(cents: int | None) -> str:
    return format_dollars(cents) if cents is not None else "-"


def expect_rpc_error(
    expected_code: StatusCode,
    action: Callable[[], object],
) -> None:
    try:
        action()
    except RpcError as error:
        if error.code is not expected_code:
            raise AssertionError(
                f"expected {expected_code.value}, got {error.code.value}: {error.message}"
            ) from error
        return
    raise AssertionError(f"expected {expected_code.value}, but call succeeded")


def run_demo(server: RpcServer) -> None:
    request_counter = 0

    def next_ctx() -> RpcContext:
        nonlocal request_counter
        request_counter += 1
        return RpcContext(request_id=f"req-{request_counter:02d}")

    locations: list[ListLocationsRow] = server.call(next_ctx(), "ListLocations")
    print(
        "  "
        + ", ".join(
            f"{location.name} ({location.available_vehicles} available)"
            for location in locations
        )
    )

    found_location: RequireLocationRow = server.call(next_ctx(), "GetLocation", 1)
    print(
        f"  {found_location.id}: {found_location.name}, "
        f"{found_location.city}, {found_location.state}"
    )

    expect_rpc_error(
        StatusCode.NOT_FOUND,
        lambda: server.call(next_ctx(), "GetLocation", 999),
    )

    vehicles: list[SearchInventoryRow] = server.call(
        next_ctx(),
        "SearchInventory",
        InventoryFilter(
            makes=["Toyota"],
            body_styles=[],
            conditions=[],
            fuel_types=[],
            location_id=None,
            min_year=None,
            max_year=None,
            min_price_cents=None,
            max_price_cents=None,
            max_mileage=None,
            include_unavailable=False,
            sort=InventorySort.PRICE_ASC,
            limit=None,
            offset=0,
        ),
    )
    print(
        f"  {len(vehicles)} matching Toyota(s): "
        + ", ".join(
            f"{vehicle.year} {vehicle.model} ({format_dollars(vehicle.price_cents)})"
            for vehicle in vehicles
        )
    )

    overview: CatalogOverview = server.call(next_ctx(), "GetCatalogOverview")
    featured = overview.featured_pick
    featured_label = (
        f"{featured.year} {featured.make} {featured.model} ({format_dollars(featured.price_cents)})"
        if featured is not None
        else "none"
    )
    print(
        f"  {len(overview.makes)} makes, {len(overview.body_styles)} body styles, "
        f"featured={featured_label}"
    )

    ranked_entries: list[PriceRankedInventoryRow] = server.call(
        next_ctx(), "GetPriceRankedInventory"
    )
    for entry in ranked_entries:
        print(
            f"  #{entry.rank_in_make} {entry.make} {entry.model} "
            f"price={format_dollars(entry.price_cents)} "
            f"prev={format_optional_dollars(entry.prev_price_cents)} "
            f"running={format_optional_dollars(entry.running_make_total_cents)}"
        )

    camry_id = "00000000-0000-4000-8000-000000000101"
    found_vehicle: GetVehicleRow = server.call(next_ctx(), "GetVehicle", camry_id)
    print(
        f"  {found_vehicle.year} {found_vehicle.make} {found_vehicle.model} "
        f"status={found_vehicle.status} price={format_dollars(found_vehicle.price_cents)}"
    )

    missing_vehicle_id = "00000000-0000-4000-8000-000000009999"
    expect_rpc_error(
        StatusCode.NOT_FOUND,
        lambda: server.call(next_ctx(), "GetVehicle", missing_vehicle_id),
    )

    updated_vehicle: UpdateVehicleRow = server.call(
        next_ctx(),
        "UpdateVehicle",
        UpdateVehicleRequest(
            vehicle_id=camry_id,
            patch=VehiclePatch(
                price_cents=PatchSet(3090000),
                mileage=PatchKeep(),
                featured=PatchKeep(),
                notes=PatchSet("Weekend special pricing."),
            ),
        ),
    )
    print(
        f"  updated {updated_vehicle.id}: "
        f"price={format_dollars(updated_vehicle.price_cents)} "
        f"notes={updated_vehicle.notes!r}"
    )

    inserted_count: int = server.call(
        next_ctx(),
        "ImportMakes",
        [
            NewMake(id=100, name="Lucid", country="USA"),
            NewMake(id=101, name="Polestar", country="Sweden"),
            NewMake(id=1, name="Toyota", country="Japan"),
        ],
    )
    print(f"  inserted {inserted_count} new make(s)")

    civic_id = "00000000-0000-4000-8000-000000000103"
    booking: BookTestDriveResponse = server.call(
        next_ctx(),
        "BookTestDrive",
        BookTestDriveRequest(
            vehicle_id=civic_id,
            customer_name="Casey Morgan",
            customer_email="casey@example.com",
            customer_phone="503-555-0177",
            scheduled_for="2026-03-01T14:00:00Z",
        ),
    )
    print(f"  booked test_drive={booking.test_drive_id} customer={booking.customer_id}")

    deleted_count: int = server.call(
        next_ctx(), "CancelTestDrive", booking.test_drive_id
    )
    print(f"  deleted {deleted_count} test drive(s)")

    rivian_id = "00000000-0000-4000-8000-000000000105"
    sale_request = RecordSaleRequest(
        vehicle_id=rivian_id,
        buyer_name="Alex Rivera",
        buyer_email="alex@example.com",
        salesperson_id=2,
        sale_price_cents=7890000,
    )
    sale: RecordSaleResponse = server.call(next_ctx(), "RecordSale", sale_request)
    print(
        f"  sale={sale.sale_id} customer={sale.customer_id} "
        f"cancelled_test_drives={sale.cancelled_test_drives}"
    )

    expect_rpc_error(
        StatusCode.FAILED_PRECONDITION,
        lambda: server.call(next_ctx(), "RecordSale", sale_request),
    )

    dashboard: GetSalesDashboardResponse = server.call(
        next_ctx(), "GetSalesDashboard", GetSalesDashboardRequest(recent_limit=5)
    )
    leaders = ", ".join(
        f"{member.full_name} ({member.deals_closed} deals, "
        f"{format_optional_dollars(member.total_revenue_cents)})"
        for member in dashboard.leaderboard
    )
    print(f"  leaderboard=[{leaders}]; recent_sales={len(dashboard.recent_sales)}")


def main() -> None:
    setup = "--setup" in sys.argv[1:]
    database_url = os.environ.get(
        "DATABASE_URL", "postgres://postgres@127.0.0.1:5432/car_dealership"
    )

    with psycopg.connect(database_url, autocommit=True) as conn:
        if setup:
            conn.execute("CREATE EXTENSION IF NOT EXISTS rpcql_pg_ext;")
            conn.execute((BASE_DIR / "schema.sql").read_text(encoding="utf-8"))
            conn.execute((BASE_DIR / "seed.sql").read_text(encoding="utf-8"))
            conn.execute(
                (BASE_DIR / "rpcql" / "sql" / "queries.sql").read_text(encoding="utf-8")
            )

        run_demo(build_server(conn))


if __name__ == "__main__":
    main()
