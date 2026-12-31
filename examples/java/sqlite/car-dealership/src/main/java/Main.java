import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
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

/** Runs the car dealership RPC microservice demo against embedded SQLite. */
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

    public static void main(String[] args) throws IOException {
        boolean setupFlag = Arrays.asList(args).contains("--setup");
        String databasePath = System.getenv("DATABASE_PATH");
        boolean shouldSetup = setupFlag;
        if (databasePath == null || databasePath.isEmpty()) {
            databasePath = ":memory:";
            shouldSetup = true;
        }

        try (Database database = Database.open(databasePath)) {
            database.execBatch("PRAGMA foreign_keys = ON;");
            if (shouldSetup) {
                database.execBatch(Files.readString(Path.of("schema.sql"), StandardCharsets.UTF_8));
                database.execBatch(Files.readString(Path.of("seed.sql"), StandardCharsets.UTF_8));
            }
            Rpc.Server<Database> server = buildServer(database);
            runDemo(server);
        }
    }

    private static Rpc.Server<Database> buildServer(Database database) {
        var server = new Rpc.Server<>(database);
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
            Rpc.RpcContext context, Database database, InventoryFilter filter) {
        requireNonNull(filter, "filter");
        return new InventoryClient(database).searchInventory(filter);
    }

    private static CatalogOverview handleGetCatalogOverview(
            Rpc.RpcContext context, Database database, Long locationId) {
        return new InventoryClient(database).catalogOverview(locationId);
    }

    private static List<PriceRankedInventoryRow> handleGetPriceRankedInventory(
            Rpc.RpcContext context, Database database, Long locationId) {
        return new InventoryClient(database).priceRankedInventory(locationId);
    }

    private static GetVehicleRow handleGetVehicle(
            Rpc.RpcContext context, Database database, String vehicleId) {
        requireNonBlank(vehicleId, "vehicleId");
        GetVehicleRow vehicle = new InventoryClient(database).getVehicle(vehicleId);
        if (vehicle == null) {
            throw new Rpc.RpcException(
                    Rpc.StatusCode.NOT_FOUND, "vehicle not found: " + vehicleId);
        }
        return vehicle;
    }

    private static RequireLocationRow handleGetLocation(
            Rpc.RpcContext context, Database database, Long locationId) {
        requireNonNull(locationId, "locationId");
        try {
            RequireLocationRow location = new ShowroomClient(database).requireLocation(locationId);
            if (location == null) {
                throw new Rpc.RpcException(
                        Rpc.StatusCode.NOT_FOUND, "location not found: " + locationId);
            }
            return location;
        } catch (RpcqlSqliteException error) {
            if (isMissingRow(error)) {
                throw new Rpc.RpcException(
                        Rpc.StatusCode.NOT_FOUND, "location not found: " + locationId, error);
            }
            throw error;
        }
    }

    private static List<ListLocationsRow> handleListLocations(
            Rpc.RpcContext context, Database database, Void ignored) {
        return new ShowroomClient(database).listLocations();
    }

    private static UpdateVehicleRow handleUpdateVehicle(
            Rpc.RpcContext context, Database database, UpdateVehicleRequest request) {
        requireNonNull(request, "request");
        requireNonBlank(request.vehicleId(), "vehicleId");
        requireNonNull(request.patch(), "patch");
        List<UpdateVehicleRow> updated =
                new InventoryClient(database).updateVehicle(request.vehicleId(), request.patch());
        if (updated.isEmpty()) {
            throw new Rpc.RpcException(
                    Rpc.StatusCode.NOT_FOUND, "vehicle not found: " + request.vehicleId());
        }
        return updated.getFirst();
    }

    private static Long handleImportMakes(
            Rpc.RpcContext context, Database database, List<NewMake> makes) {
        requireNonNull(makes, "makes");
        return new InventoryClient(database).importMakes(makes);
    }

    private static BookTestDriveResponse handleBookTestDrive(
            Rpc.RpcContext context, Database database, BookTestDriveRequest request) {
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

    private static Long handleCancelTestDrive(
            Rpc.RpcContext context, Database database, String testDriveId) {
        requireNonBlank(testDriveId, "testDriveId");
        long deletedCount = new ShowroomClient(database).deleteTestDrive(testDriveId);
        if (deletedCount == 0L) {
            throw new Rpc.RpcException(
                    Rpc.StatusCode.NOT_FOUND, "test drive not found: " + testDriveId);
        }
        return deletedCount;
    }

    private static RecordSaleResponse handleRecordSale(
            Rpc.RpcContext context, Database database, RecordSaleRequest request) {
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

    private static GetSalesDashboardResponse handleGetSalesDashboard(
            Rpc.RpcContext context, Database database, GetSalesDashboardRequest request) {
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
        UpdateVehicleRow updatedCivic = server.<UpdateVehicleRequest, UpdateVehicleRow>call(
                nextCtx(), "UpdateVehicle", new UpdateVehicleRequest(CIVIC_ID, civicPatch));
        logOk(
                "UpdateVehicle",
                updatedCivic.id() + " -> " + formatDollars(updatedCivic.priceCents())
                        + ", notes=" + updatedCivic.notes());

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
