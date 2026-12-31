import rpcql.InventoryClient
import rpcql.InventoryClient.InventorySort
import rpcql.InventoryClient.NewMake
import rpcql.InventoryClient.Patch
import rpcql.SalesClient
import rpcql.SalesClient.LeaderboardSort
import rpcql.ShowroomClient
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Path
import java.sql.DriverManager
import kotlin.math.abs

private const val CAMRY_ID = "00000000-0000-4000-8000-000000000101"
private const val RAV4_ID = "00000000-0000-4000-8000-000000000102"
private const val RIVIAN_ID = "00000000-0000-4000-8000-000000000105"
private const val MISSING_VEHICLE_ID = "00000000-0000-4000-8000-000000000999"
private const val FALLBACK_TEST_DRIVE_ID = "00000000-0000-4000-8000-000000000301"
private const val DOWNTOWN_LOCATION_ID = 1L
private const val MISSING_LOCATION_ID = 999L

fun main(args: Array<String>) {
    val setupFlag = "--setup" in args
    val databaseUrl = System.getenv("DATABASE_URL").orEmpty()
        .ifEmpty { "jdbc:mysql://127.0.0.1:3306/car_dealership?user=root&allowMultiQueries=true" }

    DriverManager.getConnection(databaseUrl).use { connection ->
        connection.autoCommit = true
        if (setupFlag) {
            connection.createStatement().use { statement ->
                statement.execute(Files.readString(Path.of("schema.sql"), StandardCharsets.UTF_8))
                while (statement.moreResults || statement.updateCount != -1) {
                }
                statement.execute(Files.readString(Path.of("seed.sql"), StandardCharsets.UTF_8))
                while (statement.moreResults || statement.updateCount != -1) {
                }
            }
        }
        InventoryClient(connection).verifySchema()
        ShowroomClient(connection).verifySchema()
        SalesClient(connection).verifySchema()

        runDemo(DealershipService(connection))
    }
}

private fun runDemo(service: DealershipService) {
    invoke(
        method = "ListLocations",
        requestId = "req-01",
        format = { response ->
            response.locations.joinToString("; ") { location ->
                "${location.id}:${location.name} (${location.availableVehicles} available)"
            }
        },
    ) { context ->
        service.listLocations(context)
    }

    invoke(
        method = "GetLocation",
        requestId = "req-02",
        format = { response ->
            val location = response.location
            "${location.name}, ${location.city}, ${location.state} (${location.phone})"
        },
    ) { context ->
        service.getLocation(context, GetLocationRequest(locationId = DOWNTOWN_LOCATION_ID))
    }

    invoke(
        method = "GetLocation",
        requestId = "req-03",
    ) { context ->
        service.getLocation(context, GetLocationRequest(locationId = MISSING_LOCATION_ID))
    }

    invoke(
        method = "SearchInventory",
        requestId = "req-04",
        format = { response ->
            response.vehicles.joinToString("; ") { vehicle ->
                "${vehicle.year} ${vehicle.make} ${vehicle.model} ${formatDollars(vehicle.priceCents)}"
            }
        },
    ) { context ->
        service.searchInventory(
            context,
            SearchInventoryRequest(
                fuelTypes = listOf("hybrid"),
                sort = InventorySort.PRICE_ASC,
            ),
        )
    }

    invoke(
        method = "GetCatalogOverview",
        requestId = "req-05",
        format = { response ->
            val overview = response.overview
            val featured = overview.featuredPick?.let { pick ->
                "${pick.year} ${pick.make} ${pick.model} (${formatDollars(pick.priceCents)})"
            } ?: "none"
            "makes=${overview.makes.size}, bodyStyles=${overview.bodyStyles.size}, featured=$featured"
        },
    ) { context ->
        service.getCatalogOverview(context, GetCatalogOverviewRequest())
    }

    invoke(
        method = "GetPriceRankedInventory",
        requestId = "req-06",
        format = { response ->
            response.vehicles.joinToString("; ") { row ->
                val previous = row.prevPriceCents?.let(::formatDollars) ?: "none"
                val runningTotal = row.runningMakeTotalCents?.let(::formatDollars) ?: "none"
                "#${row.rankInMake} ${row.make} ${row.model} ${formatDollars(row.priceCents)} (prev=$previous, total=$runningTotal)"
            }
        },
    ) { context ->
        service.getPriceRankedInventory(context, GetPriceRankedInventoryRequest())
    }

    invoke(
        method = "GetVehicle",
        requestId = "req-07",
        format = { response ->
            val vehicle = response.vehicle
            "${vehicle.year} ${vehicle.make} ${vehicle.model} [${vehicle.status}] ${formatDollars(vehicle.priceCents)}"
        },
    ) { context ->
        service.getVehicle(context, GetVehicleRequest(vehicleId = CAMRY_ID))
    }

    invoke(
        method = "GetVehicle",
        requestId = "req-08",
    ) { context ->
        service.getVehicle(context, GetVehicleRequest(vehicleId = MISSING_VEHICLE_ID))
    }

    invoke(
        method = "UpdateVehicle",
        requestId = "req-09",
        format = { response -> "updated=${response.updatedCount}" },
    ) { context ->
        service.updateVehicle(
            context,
            UpdateVehicleRequest(
                vehicleId = CAMRY_ID,
                priceCents = Patch.Set(3090000L),
                notes = Patch.Set("Reduced for weekend event."),
            ),
        )
    }

    invoke(
        method = "ImportMakes",
        requestId = "req-10",
        format = { response -> "inserted=${response.insertedCount}" },
    ) { context ->
        service.importMakes(
            context,
            ImportMakesRequest(
                makes = listOf(
                    NewMake(id = 100L, name = "Lucid", country = "USA"),
                    NewMake(id = 101L, name = "Toyota", country = "Japan"),
                ),
            ),
        )
    }

    val booked = invoke(
        method = "BookTestDrive",
        requestId = "req-11",
        format = { response -> "testDriveId=${response.testDriveId}, customerId=${response.customerId}" },
    ) { context ->
        service.bookTestDrive(
            context,
            BookTestDriveRequest(
                vehicleId = RAV4_ID,
                customerName = "Morgan Lee",
                customerEmail = "morgan@example.com",
                customerPhone = "503-555-0177",
                scheduledFor = "2026-03-01T14:00:00Z",
            ),
        )
    }

    val testDriveId = booked.value?.testDriveId ?: FALLBACK_TEST_DRIVE_ID
    invoke(
        method = "CancelTestDrive",
        requestId = "req-12",
        format = { response -> "deleted=${response.deletedCount}" },
    ) { context ->
        service.cancelTestDrive(context, CancelTestDriveRequest(testDriveId = testDriveId))
    }

    invoke(
        method = "RecordSale",
        requestId = "req-13",
        format = { response ->
            "saleId=${response.saleId}, customerId=${response.customerId}, cancelledTestDrives=${response.cancelledTestDrives}"
        },
    ) { context ->
        service.recordSale(
            context,
            RecordSaleRequest(
                vehicleId = RIVIAN_ID,
                buyerName = "Morgan Lee",
                buyerEmail = "morgan@example.com",
                salespersonId = 2L,
                salePriceCents = 7850000L,
            ),
        )
    }

    invoke(
        method = "RecordSale",
        requestId = "req-14",
    ) { context ->
        service.recordSale(
            context,
            RecordSaleRequest(
                vehicleId = RIVIAN_ID,
                buyerName = "Morgan Lee",
                buyerEmail = "morgan@example.com",
                salespersonId = 2L,
                salePriceCents = 7850000L,
            ),
        )
    }

    invoke(
        method = "GetSalesDashboard",
        requestId = "req-15",
        format = { response ->
            val leaders = response.leaderboard.joinToString("; ") { entry ->
                val revenue = entry.totalRevenueCents?.let(::formatDollars) ?: "$0.00"
                "${entry.fullName}: ${entry.dealsClosed} deals ($revenue)"
            }
            "recentSales=${response.recentSales.size}, leaderboard=[$leaders]"
        },
    ) { context ->
        service.getSalesDashboard(
            context,
            GetSalesDashboardRequest(
                activeOnly = true,
                sort = LeaderboardSort.REVENUE_DESC,
                recentLimit = 5L,
            ),
        )
    }
}

private fun formatDollars(cents: Long): String {
    val sign = if (cents < 0L) "-" else ""
    val absoluteCents = abs(cents)
    return "$sign$${absoluteCents / 100L}.${(absoluteCents % 100L).toString().padStart(2, '0')}"
}
