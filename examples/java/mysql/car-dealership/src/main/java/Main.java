import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.sql.Connection;
import java.sql.DriverManager;
import java.sql.SQLException;
import java.sql.Statement;
import java.util.Arrays;
import java.util.List;
import java.util.function.Function;
import rpcql.InventoryClient;
import rpcql.InventoryClient.CatalogOverview;
import rpcql.InventoryClient.CatalogOverviewFeaturedPickRow;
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
import rpcql.ShowroomClient.ListLocationsRow;

/** Runs the DealershipService RPC microservice demo against MySQL via JDBC. */
public final class Main {
    private static final String CAMRY_ID = "00000000-0000-4000-8000-000000000101";
    private static final String RAV4_ID = "00000000-0000-4000-8000-000000000102";
    private static final String CIVIC_ID = "00000000-0000-4000-8000-000000000103";
    private static final String MISSING_VEHICLE_ID = "00000000-0000-4000-8000-000000000999";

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

            DealershipService service = new DealershipService(connection);
            runDemo(service);
        }
    }

    private static void drainResults(Statement statement) throws SQLException {
        while (statement.getMoreResults() || statement.getUpdateCount() != -1) {
        }
    }

    private static void runDemo(DealershipService service) {
        call(
                "req-01",
                "listLocations",
                context -> service.listLocations(context, new DealershipService.ListLocationsRequest()),
                response -> {
                    String summary = response.locations().stream()
                            .map(Main::formatLocationCount)
                            .reduce((left, right) -> left + ", " + right)
                            .orElse("none");
                    return response.locations().size() + " locations [" + summary + "]";
                });

        call(
                "req-02",
                "getLocation",
                context -> service.getLocation(context, new DealershipService.GetLocationRequest(1L)),
                response -> response.location().name()
                        + " (" + response.location().city() + ", " + response.location().state() + ")");

        call(
                "req-03",
                "getLocation",
                context -> service.getLocation(context, new DealershipService.GetLocationRequest(9999L)),
                response -> response.location().name());

        call(
                "req-04",
                "getCatalogOverview",
                context -> service.getCatalogOverview(
                        context, new DealershipService.GetCatalogOverviewRequest(null)),
                response -> formatOverview(response.overview()));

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
        call(
                "req-05",
                "searchInventory",
                context -> service.searchInventory(
                        context, new DealershipService.SearchInventoryRequest(hybridFilter)),
                response -> {
                    String labels = response.vehicles().stream()
                            .map(Main::formatSearchRow)
                            .reduce((left, right) -> left + ", " + right)
                            .orElse("none");
                    return response.vehicles().size() + " hybrid vehicles [" + labels + "]";
                });

        call(
                "req-06",
                "getPriceRankedInventory",
                context -> service.getPriceRankedInventory(
                        context, new DealershipService.GetPriceRankedInventoryRequest(null)),
                response -> {
                    String labels = response.rankedVehicles().stream()
                            .map(Main::formatRankedRow)
                            .reduce((left, right) -> left + "; " + right)
                            .orElse("none");
                    return response.rankedVehicles().size() + " rows [" + labels + "]";
                });

        call(
                "req-07",
                "getVehicle",
                context -> service.getVehicle(context, new DealershipService.GetVehicleRequest(CAMRY_ID)),
                response -> response.vehicle().year() + " " + response.vehicle().make() + " "
                        + response.vehicle().model() + " " + formatDollars(response.vehicle().priceCents())
                        + " [" + response.vehicle().status() + "]");

        call(
                "req-08",
                "getVehicle",
                context -> service.getVehicle(
                        context, new DealershipService.GetVehicleRequest(MISSING_VEHICLE_ID)),
                response -> response.vehicle().id());

        VehiclePatch civicPatch = new VehiclePatch(
                new Patch.Set<>(2_140_000L),
                new Patch.Keep<>(),
                new Patch.Keep<>(),
                new Patch.Set<>("Freshly detailed."));
        call(
                "req-09",
                "updateVehicle",
                context -> service.updateVehicle(
                        context, new DealershipService.UpdateVehicleRequest(CIVIC_ID, civicPatch)),
                response -> CIVIC_ID + " -> updated " + response.updatedCount() + " row");

        List<NewMake> newMakes = List.of(
                new NewMake(5L, "Lucid", "USA"),
                new NewMake(99L, "Toyota", "Japan"));
        call(
                "req-10",
                "importMakes",
                context -> service.importMakes(
                        context, new DealershipService.ImportMakesRequest(newMakes)),
                response -> "inserted " + response.insertedCount() + " of " + newMakes.size());

        DealershipService.BookTestDriveResponse firstBooking = call(
                "req-11",
                "bookTestDrive",
                context -> service.bookTestDrive(
                        context,
                        new DealershipService.BookTestDriveRequest(
                                RAV4_ID,
                                "Casey Morgan",
                                "casey@example.com",
                                "503-555-0177",
                                2L,
                                "2026-03-01T14:00:00Z")),
                response -> "testDriveId=" + response.testDriveId());

        if (firstBooking != null) {
            String bookingId = firstBooking.testDriveId();
            call(
                    "req-12",
                    "cancelTestDrive",
                    context -> service.cancelTestDrive(
                            context, new DealershipService.CancelTestDriveRequest(bookingId)),
                    response -> "deleted " + response.deletedCount());

            call(
                    "req-13",
                    "cancelTestDrive",
                    context -> service.cancelTestDrive(
                            context, new DealershipService.CancelTestDriveRequest(bookingId)),
                    response -> "deleted " + response.deletedCount());
        }

        call(
                "req-14",
                "bookTestDrive",
                context -> service.bookTestDrive(
                        context,
                        new DealershipService.BookTestDriveRequest(
                                RAV4_ID,
                                "Casey Morgan",
                                "casey@example.com",
                                "503-555-0177",
                                2L,
                                "2026-03-02T16:00:00Z")),
                response -> "testDriveId=" + response.testDriveId());

        DealershipService.RecordSaleRequest saleRequest = new DealershipService.RecordSaleRequest(
                RAV4_ID, "Casey Morgan", "casey@example.com", 2L, 2_950_000L);
        call(
                "req-15",
                "recordSale",
                context -> service.recordSale(context, saleRequest),
                response -> "saleId=" + response.saleId()
                        + ", cancelledTestDrives=" + response.cancelledTestDrives());

        call(
                "req-16",
                "recordSale",
                context -> service.recordSale(context, saleRequest),
                response -> "saleId=" + response.saleId());

        call(
                "req-17",
                "getSalesDashboard",
                context -> service.getSalesDashboard(
                        context,
                        new DealershipService.GetSalesDashboardRequest(
                                null, true, LeaderboardSort.REVENUE_DESC, 5L)),
                response -> {
                    String leaders = response.leaderboard().stream()
                            .map(Main::formatLeaderRow)
                            .reduce((left, right) -> left + ", " + right)
                            .orElse("none");
                    String recent = response.recentSales().stream()
                            .map(Main::formatRecentSale)
                            .reduce((left, right) -> left + "; " + right)
                            .orElse("none");
                    return "leaderboard=[" + leaders + "], recent=[" + recent + "]";
                });
    }

    private static <T> T call(
            String requestId,
            String method,
            Rpc.Handler<T> handler,
            Function<T, String> formatter) {
        try {
            T response = Rpc.invoke(requestId, handler);
            System.out.printf("[%s] %-23s -> %-19s %s%n",
                    requestId, method, Rpc.StatusCode.OK, formatter.apply(response));
            return response;
        } catch (Rpc.RpcException rpcError) {
            System.out.printf("[%s] %-23s -> %-19s %s%n",
                    requestId, method, rpcError.code(), rpcError.getMessage());
            return null;
        }
    }

    private static String formatLocationCount(ListLocationsRow location) {
        return location.name() + "=" + location.availableVehicles();
    }

    private static String formatOverview(CatalogOverview overview) {
        CatalogOverviewFeaturedPickRow pick = overview.featuredPick();
        String pickText = pick == null
                ? "none"
                : pick.year() + " " + pick.make() + " " + pick.model() + " " + formatDollars(pick.priceCents());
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
