import java.sql.Connection;
import java.sql.PreparedStatement;
import java.sql.ResultSet;
import java.sql.SQLException;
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
import rpcql.InventoryClient.VehiclePatch;
import rpcql.SalesClient;
import rpcql.SalesClient.LeaderboardSort;
import rpcql.SalesClient.RecentSalesRow;
import rpcql.SalesClient.SalespersonLeaderboardRow;
import rpcql.ShowroomClient;
import rpcql.ShowroomClient.GetCustomerByEmailRow;
import rpcql.ShowroomClient.ListLocationsRow;
import rpcql.ShowroomClient.RequireLocationRow;

/** Backend RPC service calling generated rpcql clients directly over MySQL JDBC. */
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
    public record UpdateVehicleResponse(long updatedCount) {}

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

    private final Connection connection;

    public DealershipService(Connection connection) {
        this.connection = Objects.requireNonNull(connection, "connection");
    }

    public SearchInventoryResponse searchInventory(
            Rpc.RpcContext context, SearchInventoryRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        requireNonNull(request.filter(), "filter");
        try {
            List<SearchInventoryRow> vehicles =
                    new InventoryClient(connection).searchInventory(request.filter());
            return new SearchInventoryResponse(vehicles);
        } catch (SQLException sqlError) {
            throw internalError(sqlError);
        }
    }

    public GetCatalogOverviewResponse getCatalogOverview(
            Rpc.RpcContext context, GetCatalogOverviewRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        try {
            CatalogOverview overview =
                    new InventoryClient(connection).catalogOverview(request.locationId());
            return new GetCatalogOverviewResponse(overview);
        } catch (SQLException sqlError) {
            throw internalError(sqlError);
        }
    }

    public GetPriceRankedInventoryResponse getPriceRankedInventory(
            Rpc.RpcContext context, GetPriceRankedInventoryRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        try {
            List<PriceRankedInventoryRow> ranked =
                    new InventoryClient(connection).priceRankedInventory(request.locationId());
            return new GetPriceRankedInventoryResponse(ranked);
        } catch (SQLException sqlError) {
            throw internalError(sqlError);
        }
    }

    public GetVehicleResponse getVehicle(Rpc.RpcContext context, GetVehicleRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        requireNonBlank(request.vehicleId(), "vehicleId");
        try {
            GetVehicleRow vehicle =
                    new InventoryClient(connection).getVehicle(request.vehicleId());
            if (vehicle == null) {
                throw new Rpc.RpcException(
                        Rpc.StatusCode.NOT_FOUND, "vehicle not found: " + request.vehicleId());
            }
            return new GetVehicleResponse(vehicle);
        } catch (SQLException sqlError) {
            throw internalError(sqlError);
        }
    }

    public GetLocationResponse getLocation(Rpc.RpcContext context, GetLocationRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        try {
            RequireLocationRow location =
                    new ShowroomClient(connection).requireLocation(request.locationId());
            if (location == null) {
                throw new Rpc.RpcException(
                        Rpc.StatusCode.NOT_FOUND, "location not found: " + request.locationId());
            }
            return new GetLocationResponse(location);
        } catch (SQLException sqlError) {
            if (isMissingRow(sqlError)) {
                throw new Rpc.RpcException(
                        Rpc.StatusCode.NOT_FOUND,
                        "location not found: " + request.locationId(),
                        sqlError);
            }
            throw internalError(sqlError);
        }
    }

    public ListLocationsResponse listLocations(
            Rpc.RpcContext context, ListLocationsRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        try {
            List<ListLocationsRow> locations = new ShowroomClient(connection).listLocations();
            return new ListLocationsResponse(locations);
        } catch (SQLException sqlError) {
            throw internalError(sqlError);
        }
    }

    public UpdateVehicleResponse updateVehicle(
            Rpc.RpcContext context, UpdateVehicleRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        requireNonBlank(request.vehicleId(), "vehicleId");
        requireNonNull(request.patch(), "patch");
        try {
            long updatedCount = new InventoryClient(connection)
                    .updateVehicle(request.vehicleId(), request.patch());
            if (updatedCount == 0L) {
                throw new Rpc.RpcException(
                        Rpc.StatusCode.NOT_FOUND, "vehicle not found: " + request.vehicleId());
            }
            return new UpdateVehicleResponse(updatedCount);
        } catch (SQLException sqlError) {
            throw internalError(sqlError);
        }
    }

    public ImportMakesResponse importMakes(Rpc.RpcContext context, ImportMakesRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        requireNonNull(request.makes(), "makes");
        try {
            long insertedCount = new InventoryClient(connection).importMakes(request.makes());
            return new ImportMakesResponse(insertedCount);
        } catch (SQLException sqlError) {
            throw internalError(sqlError);
        }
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
        boolean committed = false;
        try {
            connection.setAutoCommit(false);
            String lockSql = "SELECT status FROM vehicles WHERE id = ? FOR UPDATE";
            try (PreparedStatement lockStatement = connection.prepareStatement(lockSql)) {
                lockStatement.setString(1, request.vehicleId());
                try (ResultSet resultSet = lockStatement.executeQuery()) {
                    if (!resultSet.next()) {
                        throw new Rpc.RpcException(
                                Rpc.StatusCode.NOT_FOUND,
                                "vehicle not found: " + request.vehicleId());
                    }
                    if (!"available".equals(resultSet.getString(1))) {
                        throw new Rpc.RpcException(
                                Rpc.StatusCode.FAILED_PRECONDITION,
                                "vehicle is not available: " + request.vehicleId());
                    }
                }
            }
            ShowroomClient showroomClient = new ShowroomClient(connection);
            showroomClient.upsertCustomer(
                    UUID.randomUUID().toString(),
                    request.customerName(),
                    request.customerEmail(),
                    request.customerPhone());
            GetCustomerByEmailRow customer =
                    showroomClient.getCustomerByEmail(request.customerEmail());
            if (customer == null) {
                throw new Rpc.RpcException(
                        Rpc.StatusCode.INTERNAL,
                        "customer missing after upsert: " + request.customerEmail());
            }
            showroomClient.insertTestDrive(
                    testDriveId,
                    request.vehicleId(),
                    customer.id(),
                    request.salespersonId(),
                    request.scheduledFor());
            connection.commit();
            committed = true;
            return new BookTestDriveResponse(testDriveId, customer.id());
        } catch (SQLException sqlError) {
            throw internalError(sqlError);
        } finally {
            finishTransaction(committed);
        }
    }

    public CancelTestDriveResponse cancelTestDrive(
            Rpc.RpcContext context, CancelTestDriveRequest request) {
        Objects.requireNonNull(context, "context");
        requireNonNull(request, "request");
        requireNonBlank(request.testDriveId(), "testDriveId");
        try {
            long deletedCount =
                    new ShowroomClient(connection).deleteTestDrive(request.testDriveId());
            if (deletedCount == 0L) {
                throw new Rpc.RpcException(
                        Rpc.StatusCode.NOT_FOUND, "test drive not found: " + request.testDriveId());
            }
            return new CancelTestDriveResponse(deletedCount);
        } catch (SQLException sqlError) {
            throw internalError(sqlError);
        }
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

        String saleId = UUID.randomUUID().toString();
        boolean committed = false;
        try {
            connection.setAutoCommit(false);
            long updatedCount =
                    new InventoryClient(connection).markVehicleSold(request.vehicleId());
            if (updatedCount == 0L) {
                throw new Rpc.RpcException(
                        Rpc.StatusCode.FAILED_PRECONDITION,
                        "vehicle is not available: " + request.vehicleId());
            }
            ShowroomClient showroomClient = new ShowroomClient(connection);
            long cancelledTestDrives =
                    showroomClient.cancelScheduledTestDrives(request.vehicleId());
            showroomClient.upsertCustomer(
                    UUID.randomUUID().toString(),
                    request.customerName(),
                    request.customerEmail(),
                    null);
            GetCustomerByEmailRow customer =
                    showroomClient.getCustomerByEmail(request.customerEmail());
            if (customer == null) {
                throw new Rpc.RpcException(
                        Rpc.StatusCode.INTERNAL,
                        "customer missing after upsert: " + request.customerEmail());
            }
            new SalesClient(connection).recordSale(
                    saleId,
                    request.vehicleId(),
                    customer.id(),
                    request.salespersonId(),
                    request.salePriceCents());
            connection.commit();
            committed = true;
            return new RecordSaleResponse(saleId, customer.id(), cancelledTestDrives);
        } catch (SQLException sqlError) {
            throw internalError(sqlError);
        } finally {
            finishTransaction(committed);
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
        try {
            SalesClient salesClient = new SalesClient(connection);
            List<SalespersonLeaderboardRow> leaderboard = salesClient.salespersonLeaderboard(
                    request.locationId(), request.activeOnly(), request.sort());
            List<RecentSalesRow> recentSales = salesClient.recentSales(request.recentLimit());
            return new GetSalesDashboardResponse(leaderboard, recentSales);
        } catch (SQLException sqlError) {
            throw internalError(sqlError);
        }
    }

    private void finishTransaction(boolean committed) {
        try {
            if (!committed) {
                connection.rollback();
            }
        } catch (SQLException ignored) {
        } finally {
            try {
                connection.setAutoCommit(true);
            } catch (SQLException ignored) {
            }
        }
    }

    private static boolean isMissingRow(Throwable error) {
        String message = error.getMessage();
        return message != null && (message.contains("got 0") || message.contains("no row"));
    }

    private static Rpc.RpcException internalError(SQLException sqlError) {
        return new Rpc.RpcException(Rpc.StatusCode.INTERNAL, sqlError.getMessage(), sqlError);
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
