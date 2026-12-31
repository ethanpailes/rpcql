"""Car dealership backend RPC microservice example backed by MySQL and pymysql."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass, field
import os
from pathlib import Path
import sys
from typing import Any
from urllib.parse import unquote, urlsplit
import uuid

from rpc import ResponseType, RpcContext, RpcError, StatusCode, call_rpc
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
class SearchInventoryRequest:
    makes: list[str] = field(default_factory=list)
    body_styles: list[str] = field(default_factory=list)
    conditions: list[str] = field(default_factory=list)
    fuel_types: list[str] = field(default_factory=list)
    location_id: int | None = None
    min_year: int | None = None
    max_year: int | None = None
    min_price_cents: int | None = None
    max_price_cents: int | None = None
    max_mileage: int | None = None
    include_unavailable: bool = False
    sort: InventorySort = InventorySort.FEATURED_FIRST
    limit: int | None = None
    offset: int = 0


@dataclass(frozen=True)
class SearchInventoryResponse:
    vehicles: list[SearchInventoryRow]


@dataclass(frozen=True)
class GetCatalogOverviewRequest:
    location_id: int | None = None


@dataclass(frozen=True)
class GetCatalogOverviewResponse:
    overview: CatalogOverview


@dataclass(frozen=True)
class GetPriceRankedInventoryRequest:
    location_id: int | None = None


@dataclass(frozen=True)
class GetPriceRankedInventoryResponse:
    entries: list[PriceRankedInventoryRow]


@dataclass(frozen=True)
class GetVehicleRequest:
    vehicle_id: str


@dataclass(frozen=True)
class GetVehicleResponse:
    vehicle: GetVehicleRow


@dataclass(frozen=True)
class GetLocationRequest:
    location_id: int


@dataclass(frozen=True)
class GetLocationResponse:
    location: RequireLocationRow


@dataclass(frozen=True)
class ListLocationsRequest:
    pass


@dataclass(frozen=True)
class ListLocationsResponse:
    locations: list[ListLocationsRow]


@dataclass(frozen=True)
class UpdateVehicleRequest:
    vehicle_id: str
    patch: VehiclePatch


@dataclass(frozen=True)
class UpdateVehicleResponse:
    vehicle: GetVehicleRow


@dataclass(frozen=True)
class ImportMakesRequest:
    makes: list[NewMake]


@dataclass(frozen=True)
class ImportMakesResponse:
    inserted_count: int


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
class CancelTestDriveRequest:
    test_drive_id: str


@dataclass(frozen=True)
class CancelTestDriveResponse:
    deleted_count: int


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


class DealershipService:
    """Backend RPC service calling generated rpcql clients directly."""

    def __init__(self, conn: Any) -> None:
        self._conn = conn

    def search_inventory(
        self, context: RpcContext, request: SearchInventoryRequest
    ) -> SearchInventoryResponse:
        inventory_filter = InventoryFilter(
            makes=request.makes,
            body_styles=request.body_styles,
            conditions=request.conditions,
            fuel_types=request.fuel_types,
            location_id=request.location_id,
            min_year=request.min_year,
            max_year=request.max_year,
            min_price_cents=request.min_price_cents,
            max_price_cents=request.max_price_cents,
            max_mileage=request.max_mileage,
            include_unavailable=request.include_unavailable,
            sort=request.sort,
            limit=request.limit,
            offset=request.offset,
        )
        vehicles = InventoryClient(self._conn).search_inventory(inventory_filter)
        return SearchInventoryResponse(vehicles=vehicles)

    def get_catalog_overview(
        self, context: RpcContext, request: GetCatalogOverviewRequest
    ) -> GetCatalogOverviewResponse:
        overview = InventoryClient(self._conn).catalog_overview(request.location_id)
        return GetCatalogOverviewResponse(overview=overview)

    def get_price_ranked_inventory(
        self, context: RpcContext, request: GetPriceRankedInventoryRequest
    ) -> GetPriceRankedInventoryResponse:
        entries = InventoryClient(self._conn).price_ranked_inventory(request.location_id)
        return GetPriceRankedInventoryResponse(entries=entries)

    def get_vehicle(
        self, context: RpcContext, request: GetVehicleRequest
    ) -> GetVehicleResponse:
        vehicle = InventoryClient(self._conn).get_vehicle(request.vehicle_id)
        if vehicle is None:
            raise RpcError(
                StatusCode.NOT_FOUND, f"vehicle {request.vehicle_id} not found"
            )
        return GetVehicleResponse(vehicle=vehicle)

    def get_location(
        self, context: RpcContext, request: GetLocationRequest
    ) -> GetLocationResponse:
        try:
            location = ShowroomClient(self._conn).require_location(request.location_id)
        except ValueError as error:
            if "expected exactly 1 row, got 0" in str(error):
                raise RpcError(
                    StatusCode.NOT_FOUND, f"location {request.location_id} not found"
                ) from error
            raise
        return GetLocationResponse(location=location)

    def list_locations(
        self, context: RpcContext, request: ListLocationsRequest
    ) -> ListLocationsResponse:
        locations = ShowroomClient(self._conn).list_locations()
        return ListLocationsResponse(locations=locations)

    def update_vehicle(
        self, context: RpcContext, request: UpdateVehicleRequest
    ) -> UpdateVehicleResponse:
        inventory_client = InventoryClient(self._conn)
        updated_count = inventory_client.update_vehicle(
            request.vehicle_id, request.patch
        )
        if updated_count == 0:
            raise RpcError(
                StatusCode.NOT_FOUND, f"vehicle {request.vehicle_id} not found"
            )
        vehicle = inventory_client.get_vehicle(request.vehicle_id)
        if vehicle is None:
            raise RpcError(
                StatusCode.NOT_FOUND, f"vehicle {request.vehicle_id} not found"
            )
        return UpdateVehicleResponse(vehicle=vehicle)

    def import_makes(
        self, context: RpcContext, request: ImportMakesRequest
    ) -> ImportMakesResponse:
        inserted_count = InventoryClient(self._conn).import_makes(request.makes)
        return ImportMakesResponse(inserted_count=inserted_count)

    def book_test_drive(
        self, context: RpcContext, request: BookTestDriveRequest
    ) -> BookTestDriveResponse:
        if not request.customer_email.strip():
            raise RpcError(StatusCode.INVALID_ARGUMENT, "customer_email is required")

        self._conn.begin()
        try:
            with self._conn.cursor() as cursor:
                cursor.execute(
                    "SELECT 1 FROM vehicles WHERE id = %s AND status = 'available' FOR UPDATE",
                    (request.vehicle_id,),
                )
                if cursor.fetchone() is None:
                    raise RpcError(
                        StatusCode.FAILED_PRECONDITION,
                        f"vehicle {request.vehicle_id} is not available",
                    )
            showroom_client = ShowroomClient(self._conn)
            showroom_client.upsert_customer(
                str(uuid.uuid4()),
                request.customer_name,
                request.customer_email,
                request.customer_phone,
            )
            customer = showroom_client.get_customer_by_email(request.customer_email)
            if customer is None:
                raise RpcError(
                    StatusCode.INTERNAL,
                    f"customer {request.customer_email} missing after upsert",
                )
            test_drive_id = str(uuid.uuid4())
            showroom_client.insert_test_drive(
                test_drive_id,
                request.vehicle_id,
                customer.id,
                request.salesperson_id,
                request.scheduled_for,
            )
            self._conn.commit()
        except Exception:
            self._conn.rollback()
            raise
        return BookTestDriveResponse(
            test_drive_id=test_drive_id, customer_id=customer.id
        )

    def cancel_test_drive(
        self, context: RpcContext, request: CancelTestDriveRequest
    ) -> CancelTestDriveResponse:
        deleted_count = ShowroomClient(self._conn).delete_test_drive(
            request.test_drive_id
        )
        if deleted_count == 0:
            raise RpcError(
                StatusCode.NOT_FOUND, f"test drive {request.test_drive_id} not found"
            )
        return CancelTestDriveResponse(deleted_count=deleted_count)

    def record_sale(
        self, context: RpcContext, request: RecordSaleRequest
    ) -> RecordSaleResponse:
        if request.sale_price_cents <= 0:
            raise RpcError(
                StatusCode.INVALID_ARGUMENT, "sale_price_cents must be positive"
            )

        self._conn.begin()
        try:
            updated_count = InventoryClient(self._conn).mark_vehicle_sold(
                request.vehicle_id
            )
            if updated_count == 0:
                raise RpcError(
                    StatusCode.FAILED_PRECONDITION,
                    f"vehicle {request.vehicle_id} is not available for sale",
                )
            showroom_client = ShowroomClient(self._conn)
            cancelled_count = showroom_client.cancel_scheduled_test_drives(
                request.vehicle_id
            )
            showroom_client.upsert_customer(
                str(uuid.uuid4()),
                request.buyer_name,
                request.buyer_email,
                None,
            )
            customer = showroom_client.get_customer_by_email(request.buyer_email)
            if customer is None:
                raise RpcError(
                    StatusCode.INTERNAL,
                    f"customer {request.buyer_email} missing after upsert",
                )
            sale_id = str(uuid.uuid4())
            SalesClient(self._conn).record_sale(
                sale_id,
                request.vehicle_id,
                customer.id,
                request.salesperson_id,
                request.sale_price_cents,
            )
            self._conn.commit()
        except Exception:
            self._conn.rollback()
            raise
        return RecordSaleResponse(
            sale_id=sale_id,
            customer_id=customer.id,
            cancelled_test_drives=cancelled_count,
        )

    def get_sales_dashboard(
        self, context: RpcContext, request: GetSalesDashboardRequest
    ) -> GetSalesDashboardResponse:
        sales_client = SalesClient(self._conn)
        leaderboard = sales_client.salesperson_leaderboard(
            request.location_id, request.active_only, request.sort
        )
        recent_sales = sales_client.recent_sales(request.recent_limit)
        return GetSalesDashboardResponse(
            leaderboard=leaderboard, recent_sales=recent_sales
        )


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


def run_demo(service: DealershipService) -> None:
    request_counter = 0

    def dispatch(
        method_name: str, handler: Callable[[RpcContext], ResponseType]
    ) -> ResponseType:
        nonlocal request_counter
        request_counter += 1
        context = RpcContext(request_id=f"req-{request_counter:02d}")
        return call_rpc(method_name, context, lambda: handler(context))

    locations_response = dispatch(
        "ListLocations",
        lambda context: service.list_locations(context, ListLocationsRequest()),
    )
    print(
        "  "
        + ", ".join(
            f"{location.name} ({location.available_vehicles} available)"
            for location in locations_response.locations
        )
    )

    location_response = dispatch(
        "GetLocation",
        lambda context: service.get_location(
            context, GetLocationRequest(location_id=1)
        ),
    )
    found_location = location_response.location
    print(
        f"  {found_location.id}: {found_location.name}, "
        f"{found_location.city}, {found_location.state}"
    )

    expect_rpc_error(
        StatusCode.NOT_FOUND,
        lambda: dispatch(
            "GetLocation",
            lambda context: service.get_location(
                context, GetLocationRequest(location_id=999)
            ),
        ),
    )

    search_response = dispatch(
        "SearchInventory",
        lambda context: service.search_inventory(
            context,
            SearchInventoryRequest(makes=["Toyota"], sort=InventorySort.PRICE_ASC),
        ),
    )
    print(
        f"  {len(search_response.vehicles)} matching Toyota(s): "
        + ", ".join(
            f"{vehicle.year} {vehicle.model} ({format_dollars(vehicle.price_cents)})"
            for vehicle in search_response.vehicles
        )
    )

    overview_response = dispatch(
        "GetCatalogOverview",
        lambda context: service.get_catalog_overview(
            context, GetCatalogOverviewRequest()
        ),
    )
    overview = overview_response.overview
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

    ranked_response = dispatch(
        "GetPriceRankedInventory",
        lambda context: service.get_price_ranked_inventory(
            context, GetPriceRankedInventoryRequest()
        ),
    )
    for entry in ranked_response.entries:
        print(
            f"  #{entry.rank_in_make} {entry.make} {entry.model} "
            f"price={format_dollars(entry.price_cents)} "
            f"prev={format_optional_dollars(entry.prev_price_cents)} "
            f"running={format_optional_dollars(entry.running_make_total_cents)}"
        )

    camry_id = "00000000-0000-4000-8000-000000000101"
    vehicle_response = dispatch(
        "GetVehicle",
        lambda context: service.get_vehicle(
            context, GetVehicleRequest(vehicle_id=camry_id)
        ),
    )
    found_vehicle = vehicle_response.vehicle
    print(
        f"  {found_vehicle.year} {found_vehicle.make} {found_vehicle.model} "
        f"status={found_vehicle.status} price={format_dollars(found_vehicle.price_cents)}"
    )

    missing_vehicle_id = "00000000-0000-4000-8000-000000009999"
    expect_rpc_error(
        StatusCode.NOT_FOUND,
        lambda: dispatch(
            "GetVehicle",
            lambda context: service.get_vehicle(
                context, GetVehicleRequest(vehicle_id=missing_vehicle_id)
            ),
        ),
    )

    update_response = dispatch(
        "UpdateVehicle",
        lambda context: service.update_vehicle(
            context,
            UpdateVehicleRequest(
                vehicle_id=camry_id,
                patch=VehiclePatch(
                    price_cents=PatchSet(3090000),
                    mileage=PatchKeep(),
                    featured=PatchKeep(),
                    notes=PatchSet("Weekend special pricing."),
                ),
            ),
        ),
    )
    updated_vehicle = update_response.vehicle
    print(
        f"  updated {updated_vehicle.id}: "
        f"price={format_dollars(updated_vehicle.price_cents)} "
        f"notes={updated_vehicle.notes!r}"
    )

    import_response = dispatch(
        "ImportMakes",
        lambda context: service.import_makes(
            context,
            ImportMakesRequest(
                makes=[
                    NewMake(id=100, name="Lucid", country="USA"),
                    NewMake(id=101, name="Polestar", country="Sweden"),
                    NewMake(id=1, name="Toyota", country="Japan"),
                ]
            ),
        ),
    )
    print(f"  inserted {import_response.inserted_count} new make(s)")

    civic_id = "00000000-0000-4000-8000-000000000103"
    booking_response = dispatch(
        "BookTestDrive",
        lambda context: service.book_test_drive(
            context,
            BookTestDriveRequest(
                vehicle_id=civic_id,
                customer_name="Casey Morgan",
                customer_email="casey@example.com",
                customer_phone="503-555-0177",
                scheduled_for="2026-03-01T14:00:00Z",
            ),
        ),
    )
    print(
        f"  booked test_drive={booking_response.test_drive_id} "
        f"customer={booking_response.customer_id}"
    )

    cancel_response = dispatch(
        "CancelTestDrive",
        lambda context: service.cancel_test_drive(
            context,
            CancelTestDriveRequest(test_drive_id=booking_response.test_drive_id),
        ),
    )
    print(f"  deleted {cancel_response.deleted_count} test drive(s)")

    rivian_id = "00000000-0000-4000-8000-000000000105"
    sale_response = dispatch(
        "RecordSale",
        lambda context: service.record_sale(
            context,
            RecordSaleRequest(
                vehicle_id=rivian_id,
                buyer_name="Alex Rivera",
                buyer_email="alex@example.com",
                salesperson_id=2,
                sale_price_cents=7890000,
            ),
        ),
    )
    print(
        f"  sale={sale_response.sale_id} customer={sale_response.customer_id} "
        f"cancelled_test_drives={sale_response.cancelled_test_drives}"
    )

    expect_rpc_error(
        StatusCode.FAILED_PRECONDITION,
        lambda: dispatch(
            "RecordSale",
            lambda context: service.record_sale(
                context,
                RecordSaleRequest(
                    vehicle_id=rivian_id,
                    buyer_name="Alex Rivera",
                    buyer_email="alex@example.com",
                    salesperson_id=2,
                    sale_price_cents=7890000,
                ),
            ),
        ),
    )

    dashboard_response = dispatch(
        "GetSalesDashboard",
        lambda context: service.get_sales_dashboard(
            context, GetSalesDashboardRequest(recent_limit=5)
        ),
    )
    leaders = ", ".join(
        f"{member.full_name} ({member.deals_closed} deals, "
        f"{format_optional_dollars(member.total_revenue_cents)})"
        for member in dashboard_response.leaderboard
    )
    print(
        f"  leaderboard=[{leaders}]; recent_sales={len(dashboard_response.recent_sales)}"
    )


def main() -> None:
    import pymysql

    setup = "--setup" in sys.argv[1:]
    database_url = os.environ.get(
        "DATABASE_URL", "mysql://root@127.0.0.1:3306/car_dealership"
    )
    parsed = urlsplit(database_url)
    client_flag = pymysql.constants.CLIENT.MULTI_STATEMENTS if setup else 0
    conn = pymysql.connect(
        host=parsed.hostname or "127.0.0.1",
        port=parsed.port or 3306,
        user=unquote(parsed.username or "root"),
        password=unquote(parsed.password or ""),
        database=parsed.path.lstrip("/") or "car_dealership",
        autocommit=True,
        client_flag=client_flag,
        charset="utf8mb4",
    )
    try:
        if setup:
            with conn.cursor() as cursor:
                cursor.execute((BASE_DIR / "schema.sql").read_text(encoding="utf-8"))
                while cursor.nextset():
                    pass
                cursor.execute((BASE_DIR / "seed.sql").read_text(encoding="utf-8"))
                while cursor.nextset():
                    pass
        InventoryClient(conn).verify_schema()
        ShowroomClient(conn).verify_schema()
        SalesClient(conn).verify_schema()

        run_demo(DealershipService(conn))
    finally:
        conn.close()


if __name__ == "__main__":
    main()
