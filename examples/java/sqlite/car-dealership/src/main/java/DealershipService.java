import java.util.List;
import java.util.Objects;
import java.util.UUID;
import rpcql.InventoryClient;
import rpcql.InventoryClient.CatalogOverview;
import rpcql.InventoryClient.GetVehicleRow;
import rpcql.InventoryClient.InventoryFilter;
import rpcql.InventoryClient.NewMake;
import rpcql.InventoryClient.PriceRankedInventoryRow;
import rpcql.InventoryClient.SearchInventoryRow;
import rpcql.InventoryClient.UpdateVehicleRow;
import rpcql.InventoryClient.VehiclePatch;
import rpcql.SalesClient;
import rpcql.SalesClient.LeaderboardSort;
import rpcql.SalesClient.RecentSalesRow;
import rpcql.SalesClient.SalespersonLeaderboardRow;
import rpcql.ShowroomClient;
import rpcql.ShowroomClient.ListLocationsRow;
import rpcql.ShowroomClient.RequireLocationRow;
import rpcqlsqlite.Database;
import rpcqlsqlite.RpcqlSqliteException;
import rpcqlsqlite.Transaction;

/** Backend RPC service calling generated rpcql clients directly against SQLite. */
public final class DealershipService {
    public record SearchInventoryRequest(InventoryFilter filter) {}
    public record SearchInventoryResponse(List<SearchInventoryRow> vehicles) {}

    public record GetCatalogOverviewRequest(Long locationId) {}
    public record GetCatalogOverviewResponse(CatalogOverview overview) {}

    public record GetPriceRankedInventoryRequest(Long locationId) {}
    public record GetPriceRankedInventoryResponse(List<PriceRankedInventoryRow> rankedVehicles) {}

    public record GetVehicleRequest(String vehicleId) {}
    public record GetVehicleResponse(GetVehicleRow vehicle) {}

    public record GetLocationRequest(long locationId) {}
    public record GetLocationResponse(RequireLocationRow location) {}

    public record ListLocationsRequest() {}
    public record ListLocationsResponse(List<ListLocationsRow> locations) {}

    public record UpdateVehicleRequest(String vehicleId, VehiclePatch patch) {}
    public record UpdateVehicleResponse(UpdateVehicleRow vehicle) {}

    public record ImportMakesRequest(List<NewMake> makes) {}
    public record ImportMakesResponse(long insertedCount) {}

    public record BookTestDriveRequest(
            String vehicleId,
            String customerName,
            String customerEmail,
            String customerPhone,
            Long salespersonId,
            String scheduledFor) {}
    public record BookTestDriveResponse(String testDriveId, String customerId) {}

    public record CancelTestDriveRequest(String testDriveId) {}
    public record CancelTestDriveResponse(long deletedCount) {}

    public record RecordSaleRequest(
            String vehicleId,
            String customerName,
            String customerEmail,
            long salespersonId,
            long salePriceCents) {}
    public record RecordSaleResponse(String saleId, String customerId, long cancelledTestDrives) {}

    public record GetSalesDashboardRequest(
            Long locationId, boolean activeOnly, LeaderboardSort sort, long recentLimit) {}
    public record GetSalesDashboardResponse(
            List<SalespersonLeaderboardRow> leaderboard, List<RecentSalesRow> recentSales) {}

    private final Database database;

    public DealershipService(Database database) {
        this.database = Objects.requireNonNull(database, "database");
    }

    public SearchInventoryResponse searchInventory(
            Rpc.RpcContext context, SearchInventoryRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        requireNonNull(request.filter(), "filter");
        List<SearchInventoryRow> vehicles =
                new InventoryClient(database).searchInventory(request.filter());
        return new SearchInventoryResponse(vehicles);
    }

    public GetCatalogOverviewResponse getCatalogOverview(
            Rpc.RpcContext context, GetCatalogOverviewRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        CatalogOverview overview =
                new InventoryClient(database).catalogOverview(request.locationId());
        return new GetCatalogOverviewResponse(overview);
    }

    public GetPriceRankedInventoryResponse getPriceRankedInventory(
            Rpc.RpcContext context, GetPriceRankedInventoryRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        List<PriceRankedInventoryRow> ranked =
                new InventoryClient(database).priceRankedInventory(request.locationId());
        return new GetPriceRankedInventoryResponse(ranked);
    }

    public GetVehicleResponse getVehicle(Rpc.RpcContext context, GetVehicleRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        requireNonBlank(request.vehicleId(), "vehicleId");
        GetVehicleRow vehicle = new InventoryClient(database).getVehicle(request.vehicleId());
        if (vehicle == null) {
            throw new Rpc.RpcException(
                    Rpc.StatusCode.NOT_FOUND, "vehicle not found: " + request.vehicleId());
        }
        return new GetVehicleResponse(vehicle);
    }

    public GetLocationResponse getLocation(Rpc.RpcContext context, GetLocationRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        try {
            RequireLocationRow location =
                    new ShowroomClient(database).requireLocation(request.locationId());
            if (location == null) {
                throw new Rpc.RpcException(
                        Rpc.StatusCode.NOT_FOUND, "location not found: " + request.locationId());
            }
            return new GetLocationResponse(location);
        } catch (RpcqlSqliteException error) {
            if (isMissingRow(error)) {
                throw new Rpc.RpcException(
                        Rpc.StatusCode.NOT_FOUND, "location not found: " + request.locationId(), error);
            }
            throw new Rpc.RpcException(Rpc.StatusCode.INTERNAL, error.getMessage(), error);
        }
    }

    public ListLocationsResponse listLocations(
            Rpc.RpcContext context, ListLocationsRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        List<ListLocationsRow> locations = new ShowroomClient(database).listLocations();
        return new ListLocationsResponse(locations);
    }

    public UpdateVehicleResponse updateVehicle(
            Rpc.RpcContext context, UpdateVehicleRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        requireNonBlank(request.vehicleId(), "vehicleId");
        requireNonNull(request.patch(), "patch");
        List<UpdateVehicleRow> updated =
                new InventoryClient(database).updateVehicle(request.vehicleId(), request.patch());
        if (updated.isEmpty()) {
            throw new Rpc.RpcException(
                    Rpc.StatusCode.NOT_FOUND, "vehicle not found: " + request.vehicleId());
        }
        return new UpdateVehicleResponse(updated.getFirst());
    }

    public ImportMakesResponse importMakes(Rpc.RpcContext context, ImportMakesRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        requireNonNull(request.makes(), "makes");
        long insertedCount = new InventoryClient(database).importMakes(request.makes());
        return new ImportMakesResponse(insertedCount);
    }

    public BookTestDriveResponse bookTestDrive(
            Rpc.RpcContext context, BookTestDriveRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        requireNonBlank(request.vehicleId(), "vehicleId");
        requireNonBlank(request.customerName(), "customerName");
        requireNonBlank(request.customerEmail(), "customerEmail");
        requireNonBlank(request.scheduledFor(), "scheduledFor");

        String testDriveId = UUID.randomUUID().toString();
        try (Transaction transaction = database.beginImmediate()) {
            GetVehicleRow vehicle =
                    new InventoryClient(transaction).getVehicle(request.vehicleId());
            if (vehicle == null) {
                throw new Rpc.RpcException(
                        Rpc.StatusCode.NOT_FOUND, "vehicle not found: " + request.vehicleId());
            }
            if (!"available".equals(vehicle.status())) {
                throw new Rpc.RpcException(
                        Rpc.StatusCode.FAILED_PRECONDITION,
                        "vehicle is not available: " + request.vehicleId());
            }
            ShowroomClient showroomClient = new ShowroomClient(transaction);
            String customerId = showroomClient.upsertCustomer(
                            UUID.randomUUID().toString(),
                            request.customerName(),
                            request.customerEmail(),
                            request.customerPhone())
                    .getFirst()
                    .id();
            showroomClient.insertTestDrive(
                    testDriveId,
                    request.vehicleId(),
                    customerId,
                    request.salespersonId(),
                    request.scheduledFor());
            transaction.commit();
            return new BookTestDriveResponse(testDriveId, customerId);
        }
    }

    public CancelTestDriveResponse cancelTestDrive(
            Rpc.RpcContext context, CancelTestDriveRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        requireNonBlank(request.testDriveId(), "testDriveId");
        long deletedCount = new ShowroomClient(database).deleteTestDrive(request.testDriveId());
        if (deletedCount == 0L) {
            throw new Rpc.RpcException(
                    Rpc.StatusCode.NOT_FOUND, "test drive not found: " + request.testDriveId());
        }
        return new CancelTestDriveResponse(deletedCount);
    }

    public RecordSaleResponse recordSale(Rpc.RpcContext context, RecordSaleRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        requireNonBlank(request.vehicleId(), "vehicleId");
        requireNonBlank(request.customerName(), "customerName");
        requireNonBlank(request.customerEmail(), "customerEmail");
        if (request.salespersonId() <= 0L) {
            throw new Rpc.RpcException(
                    Rpc.StatusCode.INVALID_ARGUMENT, "salespersonId must be positive");
        }
        if (request.salePriceCents() <= 0L) {
            throw new Rpc.RpcException(
                    Rpc.StatusCode.INVALID_ARGUMENT, "salePriceCents must be positive");
        }

        try (Transaction transaction = database.beginImmediate()) {
            long updatedCount =
                    new InventoryClient(transaction).markVehicleSold(request.vehicleId());
            if (updatedCount == 0L) {
                throw new Rpc.RpcException(
                        Rpc.StatusCode.FAILED_PRECONDITION,
                        "vehicle is not available: " + request.vehicleId());
            }
            ShowroomClient showroomClient = new ShowroomClient(transaction);
            long cancelledTestDrives =
                    showroomClient.cancelScheduledTestDrives(request.vehicleId());
            String customerId = showroomClient.upsertCustomer(
                            UUID.randomUUID().toString(),
                            request.customerName(),
                            request.customerEmail(),
                            null)
                    .getFirst()
                    .id();
            String saleId = new SalesClient(transaction).recordSale(
                            UUID.randomUUID().toString(),
                            request.vehicleId(),
                            customerId,
                            request.salespersonId(),
                            request.salePriceCents())
                    .getFirst()
                    .id();
            transaction.commit();
            return new RecordSaleResponse(saleId, customerId, cancelledTestDrives);
        }
    }

    public GetSalesDashboardResponse getSalesDashboard(
            Rpc.RpcContext context, GetSalesDashboardRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        requireNonNull(request.sort(), "sort");
        if (request.recentLimit() < 0L) {
            throw new Rpc.RpcException(
                    Rpc.StatusCode.INVALID_ARGUMENT, "recentLimit must be non-negative");
        }
        SalesClient salesClient = new SalesClient(database);
        List<SalespersonLeaderboardRow> leaderboard = salesClient.salespersonLeaderboard(
                request.locationId(), request.activeOnly(), request.sort());
        List<RecentSalesRow> recentSales = salesClient.recentSales(request.recentLimit());
        return new GetSalesDashboardResponse(leaderboard, recentSales);
    }

    private static boolean isMissingRow(Throwable error) {
        String message = error.getMessage();
        return message != null && (message.contains("got 0") || message.contains("no row"));
    }

    private static void requireNonNull(Object value, String fieldName) {
        if (value == null) {
            throw new Rpc.RpcException(
                    Rpc.StatusCode.INVALID_ARGUMENT, fieldName + " is required");
        }
    }

    private static void requireNonBlank(String value, String fieldName) {
        if (value == null || value.isBlank()) {
            throw new Rpc.RpcException(
                    Rpc.StatusCode.INVALID_ARGUMENT, fieldName + " must be non-blank");
        }
    }
}
