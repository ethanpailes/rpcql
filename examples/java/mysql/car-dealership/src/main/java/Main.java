import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.sql.Connection;
import java.sql.DriverManager;
import java.sql.PreparedStatement;
import java.sql.ResultSet;
import java.sql.SQLException;
import java.sql.Statement;
import java.util.Arrays;
import java.util.List;
import java.util.UUID;
import rpcql.InventoryClient;
import rpcql.InventoryClient.CatalogOverview;
import rpcql.InventoryClient.CatalogOverviewFeaturedPickRow;
import rpcql.InventoryClient.GetVehicleRow;
import rpcql.InventoryClient.InventoryFilter;
import rpcql.InventoryClient.InventorySort;
import rpcql.InventoryClient.NewMake;
import rpcql.InventoryClient.Patch;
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

/** Runs the car dealership RPC microservice demo against MySQL via JDBC. */
public final class Main {
    private static final String CAMRY_ID = "00000000-0000-4000-8000-000000000101";
    private static final String RAV4_ID = "00000000-0000-4000-8000-000000000102";
    private static final String CIVIC_ID = "00000000-0000-4000-8000-000000000103";
    private static final String MISSING_VEHICLE_ID = "00000000-0000-4000-8000-000000000999";

    record UpdateVehicleRequest(String vehicleId, VehiclePatch patch) {}

    record BookTestDriveRequest(
            String vehicleId,
            String customerName,
            String customerEmail,
            String customerPhone,
            Long salespersonId,
            String scheduledFor) {}

    record BookTestDriveResponse(String testDriveId, String customerId) {}

    record RecordSaleRequest(
            String vehicleId,
            String customerName,
            String customerEmail,
            long salespersonId,
            long salePriceCents) {}

    record RecordSaleResponse(String saleId, String customerId, long cancelledTestDrives) {}

    record GetSalesDashboardRequest(
            Long locationId, boolean activeOnly, LeaderboardSort sort, long recentLimit) {}

    record GetSalesDashboardResponse(
            List<SalespersonLeaderboardRow> leaderboard, List<RecentSalesRow> recentSales) {}

    private static int requestSequence;

    public static void main(String[] args) throws IOException, SQLException {
        boolean shouldSetup = Arrays.asList(args).contains("--setup");
        String databaseUrl = System.getenv("DATABASE_URL");
        if (databaseUrl == null || databaseUrl.isEmpty()) {
            databaseUrl = "jdbc:mysql://127.0.0.1:3306/car_dealership?user=root&allowMultiQueries=true";
        }

        try (Connection connection = DriverManager.getConnection(databaseUrl)) {
            connection.setAutoCommit(true);
            if (shouldSetup) {
                try (Statement statement = connection.createStatement()) {
                    statement.execute(Files.readString(Path.of("schema.sql"), StandardCharsets.UTF_8));
                    drainResults(statement);
                    statement.execute(Files.readString(Path.of("seed.sql"), StandardCharsets.UTF_8));
                    drainResults(statement);
                }
            }
            new InventoryClient(connection).verifySchema();
            new ShowroomClient(connection).verifySchema();
            new SalesClient(connection).verifySchema();

            Rpc.Server<Connection> server = buildServer(connection);
            runDemo(server);
        }
    }

    private static Rpc.Server<Connection> buildServer(Connection connection) {
        var server = new Rpc.Server<>(connection);
        server.handle("SearchInventory", Main::handleSearchInventory);
        server.handle("GetCatalogOverview", Main::handleGetCatalogOverview);
        server.handle("GetPriceRankedInventory", Main::handleGetPriceRankedInventory);
        server.handle("GetVehicle", Main::handleGetVehicle);
        server.handle("GetLocation", Main::handleGetLocation);
        server.handle("ListLocations", Main::handleListLocations);
        server.handle("UpdateVehicle", Main::handleUpdateVehicle);
        server.handle("ImportMakes", Main::handleImportMakes);
        server.handle("BookTestDrive", Main::handleBookTestDrive);
        server.handle("CancelTestDrive", Main::handleCancelTestDrive);
        server.handle("RecordSale", Main::handleRecordSale);
        server.handle("GetSalesDashboard", Main::handleGetSalesDashboard);
        return server;
    }

    private static List<SearchInventoryRow> handleSearchInventory(
            Rpc.RpcContext context, Connection connection, InventoryFilter filter)
            throws SQLException {
        requireNonNull(filter, "filter");
        return new InventoryClient(connection).searchInventory(filter);
    }

    private static CatalogOverview handleGetCatalogOverview(
            Rpc.RpcContext context, Connection connection, Long locationId) throws SQLException {
        return new InventoryClient(connection).catalogOverview(locationId);
    }

    private static List<PriceRankedInventoryRow> handleGetPriceRankedInventory(
            Rpc.RpcContext context, Connection connection, Long locationId) throws SQLException {
        return new InventoryClient(connection).priceRankedInventory(locationId);
    }

    private static GetVehicleRow handleGetVehicle(
            Rpc.RpcContext context, Connection connection, String vehicleId) throws SQLException {
        requireNonBlank(vehicleId, "vehicleId");
        GetVehicleRow vehicle = new InventoryClient(connection).getVehicle(vehicleId);
        if (vehicle == null) {
            throw new Rpc.RpcException(
                    Rpc.StatusCode.NOT_FOUND, "vehicle not found: " + vehicleId);
        }
        return vehicle;
    }

    private static RequireLocationRow handleGetLocation(
            Rpc.RpcContext context, Connection connection, Long locationId) throws SQLException {
        requireNonNull(locationId, "locationId");
        try {
            RequireLocationRow location =
                    new ShowroomClient(connection).requireLocation(locationId);
            if (location == null) {
                throw new Rpc.RpcException(
                        Rpc.StatusCode.NOT_FOUND, "location not found: " + locationId);
            }
            return location;
        } catch (SQLException sqlError) {
            if (isMissingRow(sqlError)) {
                throw new Rpc.RpcException(
                        Rpc.StatusCode.NOT_FOUND, "location not found: " + locationId, sqlError);
            }
            throw sqlError;
        }
    }

    private static List<ListLocationsRow> handleListLocations(
            Rpc.RpcContext context, Connection connection, Void ignored) throws SQLException {
        return new ShowroomClient(connection).listLocations();
    }

    private static Long handleUpdateVehicle(
            Rpc.RpcContext context, Connection connection, UpdateVehicleRequest request)
            throws SQLException {
        requireNonNull(request, "request");
        requireNonBlank(request.vehicleId(), "vehicleId");
        requireNonNull(request.patch(), "patch");
        long updatedCount =
                new InventoryClient(connection).updateVehicle(request.vehicleId(), request.patch());
        if (updatedCount == 0L) {
            throw new Rpc.RpcException(
                    Rpc.StatusCode.NOT_FOUND, "vehicle not found: " + request.vehicleId());
        }
        return updatedCount;
    }

    private static Long handleImportMakes(
            Rpc.RpcContext context, Connection connection, List<NewMake> makes)
            throws SQLException {
        requireNonNull(makes, "makes");
        return new InventoryClient(connection).importMakes(makes);
    }

    private static BookTestDriveResponse handleBookTestDrive(
            Rpc.RpcContext context, Connection connection, BookTestDriveRequest request)
            throws SQLException {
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
        } finally {
            finishTransaction(connection, committed);
        }
    }

    private static Long handleCancelTestDrive(
            Rpc.RpcContext context, Connection connection, String testDriveId) throws SQLException {
        requireNonBlank(testDriveId, "testDriveId");
        long deletedCount = new ShowroomClient(connection).deleteTestDrive(testDriveId);
        if (deletedCount == 0L) {
            throw new Rpc.RpcException(
                    Rpc.StatusCode.NOT_FOUND, "test drive not found: " + testDriveId);
        }
        return deletedCount;
    }

    private static RecordSaleResponse handleRecordSale(
            Rpc.RpcContext context, Connection connection, RecordSaleRequest request)
            throws SQLException {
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
        } finally {
            finishTransaction(connection, committed);
        }
    }

    private static GetSalesDashboardResponse handleGetSalesDashboard(
            Rpc.RpcContext context, Connection connection, GetSalesDashboardRequest request)
            throws SQLException {
        requireNonNull(request, "request");
        requireNonNull(request.sort(), "sort");
        if (request.recentLimit() < 0L) {
            throw new Rpc.RpcException(
                    Rpc.StatusCode.INVALID_ARGUMENT, "recentLimit must be non-negative");
        }
        SalesClient salesClient = new SalesClient(connection);
        List<SalespersonLeaderboardRow> leaderboard = salesClient.salespersonLeaderboard(
                request.locationId(), request.activeOnly(), request.sort());
        List<RecentSalesRow> recentSales = salesClient.recentSales(request.recentLimit());
        return new GetSalesDashboardResponse(leaderboard, recentSales);
    }

    private static void finishTransaction(Connection connection, boolean committed) {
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

    private static void drainResults(Statement statement) throws SQLException {
        while (statement.getMoreResults() || statement.getUpdateCount() != -1) {
        }
    }

    private static void runDemo(Rpc.Server<?> server) {
        List<ListLocationsRow> locations =
                server.<Void, List<ListLocationsRow>>call(nextCtx(), "ListLocations", null);
        String locationSummary = locations.stream()
                .map(Main::formatLocationCount)
                .reduce((left, right) -> left + ", " + right)
                .orElse("none");
        logOk("ListLocations", locations.size() + " locations [" + locationSummary + "]");

        RequireLocationRow location =
                server.<Long, RequireLocationRow>call(nextCtx(), "GetLocation", 1L);
        logOk(
                "GetLocation",
                location.name() + " (" + location.city() + ", " + location.state() + ")");

        try {
            RequireLocationRow missingLocation =
                    server.<Long, RequireLocationRow>call(nextCtx(), "GetLocation", 9999L);
            logOk("GetLocation", missingLocation.name());
        } catch (Rpc.RpcException rpcError) {
            logError("GetLocation", rpcError);
        }

        CatalogOverview overview =
                server.<Long, CatalogOverview>call(nextCtx(), "GetCatalogOverview", null);
        logOk("GetCatalogOverview", formatOverview(overview));

        InventoryFilter hybridFilter = new InventoryFilter(
                List.of(),
                List.of(),
                List.of(),
                List.of("hybrid"),
                null,
                null,
                null,
                null,
                null,
                null,
                false,
                InventorySort.PRICE_ASC,
                null,
                0L);
        List<SearchInventoryRow> hybridVehicles = server.<InventoryFilter, List<SearchInventoryRow>>
                call(nextCtx(), "SearchInventory", hybridFilter);
        String hybridLabels = hybridVehicles.stream()
                .map(Main::formatSearchRow)
                .reduce((left, right) -> left + ", " + right)
                .orElse("none");
        logOk("SearchInventory", hybridVehicles.size() + " hybrid vehicles [" + hybridLabels + "]");

        List<PriceRankedInventoryRow> rankedVehicles =
                server.<Long, List<PriceRankedInventoryRow>>call(
                        nextCtx(), "GetPriceRankedInventory", null);
        String rankedLabels = rankedVehicles.stream()
                .map(Main::formatRankedRow)
                .reduce((left, right) -> left + "; " + right)
                .orElse("none");
        logOk("GetPriceRankedInventory", rankedVehicles.size() + " rows [" + rankedLabels + "]");

        GetVehicleRow camry =
                server.<String, GetVehicleRow>call(nextCtx(), "GetVehicle", CAMRY_ID);
        logOk(
                "GetVehicle",
                camry.year() + " " + camry.make() + " " + camry.model()
                        + " " + formatDollars(camry.priceCents()) + " [" + camry.status() + "]");

        try {
            GetVehicleRow missingVehicle = server.<String, GetVehicleRow>call(
                    nextCtx(), "GetVehicle", MISSING_VEHICLE_ID);
            logOk("GetVehicle", missingVehicle.id());
        } catch (Rpc.RpcException rpcError) {
            logError("GetVehicle", rpcError);
        }

        VehiclePatch civicPatch = new VehiclePatch(
                new Patch.Set<>(2_140_000L),
                new Patch.Keep<>(),
                new Patch.Keep<>(),
                new Patch.Set<>("Freshly detailed."));
        long updatedRows = server.<UpdateVehicleRequest, Long>call(
                nextCtx(), "UpdateVehicle", new UpdateVehicleRequest(CIVIC_ID, civicPatch));
        logOk("UpdateVehicle", CIVIC_ID + " -> updated " + updatedRows + " row");

        List<NewMake> newMakes = List.of(
                new NewMake(5L, "Lucid", "USA"),
                new NewMake(99L, "Toyota", "Japan"));
        long insertedMakes =
                server.<List<NewMake>, Long>call(nextCtx(), "ImportMakes", newMakes);
        logOk("ImportMakes", "inserted " + insertedMakes + " of " + newMakes.size());

        BookTestDriveResponse firstBooking = server.<BookTestDriveRequest, BookTestDriveResponse>
                call(
                        nextCtx(),
                        "BookTestDrive",
                        new BookTestDriveRequest(
                                RAV4_ID,
                                "Casey Morgan",
                                "casey@example.com",
                                "503-555-0177",
                                2L,
                                "2026-03-01T14:00:00Z"));
        logOk("BookTestDrive", "testDriveId=" + firstBooking.testDriveId());

        String bookingId = firstBooking.testDriveId();
        long deletedCount =
                server.<String, Long>call(nextCtx(), "CancelTestDrive", bookingId);
        logOk("CancelTestDrive", "deleted " + deletedCount);

        try {
            long duplicateDelete =
                    server.<String, Long>call(nextCtx(), "CancelTestDrive", bookingId);
            logOk("CancelTestDrive", "deleted " + duplicateDelete);
        } catch (Rpc.RpcException rpcError) {
            logError("CancelTestDrive", rpcError);
        }

        BookTestDriveResponse secondBooking = server.<BookTestDriveRequest, BookTestDriveResponse>
                call(
                        nextCtx(),
                        "BookTestDrive",
                        new BookTestDriveRequest(
                                RAV4_ID,
                                "Casey Morgan",
                                "casey@example.com",
                                "503-555-0177",
                                2L,
                                "2026-03-02T16:00:00Z"));
        logOk("BookTestDrive", "testDriveId=" + secondBooking.testDriveId());

        RecordSaleRequest saleRequest = new RecordSaleRequest(
                RAV4_ID, "Casey Morgan", "casey@example.com", 2L, 2_950_000L);
        RecordSaleResponse sale = server.<RecordSaleRequest, RecordSaleResponse>call(
                nextCtx(), "RecordSale", saleRequest);
        logOk(
                "RecordSale",
                "saleId=" + sale.saleId() + ", cancelledTestDrives=" + sale.cancelledTestDrives());

        try {
            RecordSaleResponse duplicateSale = server.<RecordSaleRequest, RecordSaleResponse>call(
                    nextCtx(), "RecordSale", saleRequest);
            logOk("RecordSale", "saleId=" + duplicateSale.saleId());
        } catch (Rpc.RpcException rpcError) {
            logError("RecordSale", rpcError);
        }

        GetSalesDashboardResponse dashboard =
                server.<GetSalesDashboardRequest, GetSalesDashboardResponse>call(
                        nextCtx(),
                        "GetSalesDashboard",
                        new GetSalesDashboardRequest(null, true, LeaderboardSort.REVENUE_DESC, 5L));
        String leaders = dashboard.leaderboard().stream()
                .map(Main::formatLeaderRow)
                .reduce((left, right) -> left + ", " + right)
                .orElse("none");
        String recent = dashboard.recentSales().stream()
                .map(Main::formatRecentSale)
                .reduce((left, right) -> left + "; " + right)
                .orElse("none");
        logOk("GetSalesDashboard", "leaderboard=[" + leaders + "], recent=[" + recent + "]");
    }

    private static Rpc.RpcContext nextCtx() {
        requestSequence++;
        return new Rpc.RpcContext(String.format("req-%02d", requestSequence));
    }

    private static void logOk(String method, String detail) {
        System.out.printf(
                "[req-%02d] %-23s -> %-19s %s%n",
                requestSequence, method, Rpc.StatusCode.OK, detail);
    }

    private static void logError(String method, Rpc.RpcException rpcError) {
        System.out.printf(
                "[req-%02d] %-23s -> %-19s %s%n",
                requestSequence, method, rpcError.code(), rpcError.getMessage());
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

    private static String formatLocationCount(ListLocationsRow location) {
        return location.name() + "=" + location.availableVehicles();
    }

    private static String formatOverview(CatalogOverview overview) {
        CatalogOverviewFeaturedPickRow pick = overview.featuredPick();
        String pickText = pick == null
                ? "none"
                : pick.year() + " " + pick.make() + " " + pick.model()
                        + " " + formatDollars(pick.priceCents());
        return overview.makes().size() + " makes, "
                + overview.bodyStyles().size() + " body styles, featured=" + pickText;
    }

    private static String formatSearchRow(SearchInventoryRow vehicle) {
        return vehicle.year() + " " + vehicle.make() + " " + vehicle.model()
                + " " + formatDollars(vehicle.priceCents());
    }

    private static String formatRankedRow(PriceRankedInventoryRow row) {
        String prev = row.prevPriceCents() == null ? "-" : formatDollars(row.prevPriceCents());
        String total = row.runningMakeTotalCents() == null
                ? "-"
                : formatDollars(row.runningMakeTotalCents());
        return row.make() + " #" + row.rankInMake() + " " + row.model()
                + " " + formatDollars(row.priceCents()) + " (prev=" + prev + ", sum=" + total + ")";
    }

    private static String formatLeaderRow(SalespersonLeaderboardRow entry) {
        String revenue = entry.totalRevenueCents() == null
                ? "$0.00"
                : formatDollars(entry.totalRevenueCents());
        return entry.fullName() + " (" + entry.dealsClosed() + ", " + revenue + ")";
    }

    private static String formatRecentSale(RecentSalesRow sale) {
        return sale.year() + " " + sale.make() + " " + sale.model()
                + " to " + sale.customerName() + " for " + formatDollars(sale.salePriceCents());
    }

    private static String formatDollars(long cents) {
        return "$" + (cents / 100L) + "." + String.format("%02d", Math.abs(cents % 100L));
    }
}
