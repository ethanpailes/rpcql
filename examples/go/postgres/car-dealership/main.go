package main

import (
	"context"
	_ "embed"
	"errors"
	"fmt"
	"log"
	"os"
	"slices"

	"example.com/car-dealership-pg/internal/db"
	"example.com/car-dealership-pg/internal/rpcql/inventory"
	"example.com/car-dealership-pg/internal/rpcql/sales"
	"github.com/jackc/pgx/v5"
)

//go:embed schema.sql
var schemaSQL string

//go:embed seed.sql
var seedSQL string

//go:embed rpcql/sql/inventory.sql
var inventorySQL string

//go:embed rpcql/sql/showroom.sql
var showroomSQL string

//go:embed rpcql/sql/sales.sql
var salesSQL string

func formatDollars(cents int64) string {
	rem := cents % 100
	if rem < 0 {
		rem = -rem
	}
	return fmt.Sprintf("$%d.%02d", cents/100, rem)
}

func assert(cond bool, msg string) {
	if !cond {
		log.Fatalf("assertion failed: %s", msg)
	}
}

func main() {
	ctx := context.Background()
	setup := slices.Contains(os.Args[1:], "--setup")
	databaseURL := os.Getenv("DATABASE_URL")
	if databaseURL == "" {
		databaseURL = "postgres://postgres@127.0.0.1:5432/car_dealership"
	}

	conn, err := pgx.Connect(ctx, databaseURL)
	if err != nil {
		log.Fatal(err)
	}
	defer conn.Close(ctx)

	store := db.New(conn)
	if setup {
		for _, script := range []string{
			"CREATE EXTENSION IF NOT EXISTS rpcql_pg_ext;",
			schemaSQL,
			seedSQL,
		} {
			if err := store.Exec(ctx, script); err != nil {
				log.Fatal(err)
			}
		}
		fmt.Println("Applied schema.sql and seed.sql.")
	}
	for _, script := range []string{inventorySQL, showroomSQL, salesSQL} {
		if err := store.Exec(ctx, script); err != nil {
			log.Fatal(err)
		}
	}
	fmt.Println("Installed versioned rpcql modules.")
	fmt.Println()

	// Homepage: dealership locations and category counts
	locations, err := store.ListLocations(ctx)
	if err != nil {
		log.Fatal(err)
	}
	fmt.Println("== Locations ==")
	for _, loc := range locations {
		fmt.Printf("  %s (%s, %s) — %d available\n", loc.Name, loc.City, loc.State, loc.AvailableVehicles)
	}
	assert(len(locations) == 3, "expected 3 locations")
	assert(locations[0].Name == "Downtown Showroom" && locations[0].AvailableVehicles == 3, "downtown count")
	assert(locations[2].Name == "Northside EV Center" && locations[2].AvailableVehicles == 0, "northside count")

	makes, err := store.CountsByMake(ctx, nil)
	if err != nil {
		log.Fatal(err)
	}
	assert(len(makes) == 4, "expected 4 makes")

	styles, err := store.CountsByBodyStyle(ctx)
	if err != nil {
		log.Fatal(err)
	}
	assert(len(styles) == 3, "expected 3 body styles")

	// Public inventory search
	allAvailable, err := store.SearchInventory(ctx, db.DefaultInventoryFilter())
	if err != nil {
		log.Fatal(err)
	}
	fmt.Printf("\n== All Available Vehicles (%d) ==\n", len(allAvailable))
	for _, vehicle := range allAvailable {
		fmt.Printf("  %d %s %s [%s] — %s (%d mi) @ %s\n",
			vehicle.Year, vehicle.Make, vehicle.Model, vehicle.Fuel,
			formatDollars(vehicle.PriceCents), vehicle.Mileage, vehicle.LocationName)
	}
	assert(len(allAvailable) == 5 && allAvailable[0].Featured, "all available")

	filter := db.DefaultInventoryFilter()
	filter.Makes = []string{"Toyota", "Honda"}
	filter.MaxPriceCents = db.Ptr(int64(3_100_000))
	filter.Sort = inventory.InventorySortPriceAsc
	filtered, err := store.SearchInventory(ctx, filter)
	if err != nil {
		log.Fatal(err)
	}
	assert(len(filtered) == 2 && filtered[0].Model == "Civic" && filtered[1].Model == "RAV4", "filtered search")

	// Vehicle detail page
	rivianID := "00000000-0000-4000-8000-000000000105"
	detail, err := store.GetVehicle(ctx, rivianID)
	if err != nil {
		log.Fatal(err)
	}
	assert(detail != nil && detail.Status == "available", "rivian available")

	// Write flow: patch vehicle, create customer, schedule test drive, complete sale
	patch := db.DefaultVehiclePatch()
	patch.PriceCents = inventory.PatchSet[int64]{Value: 7_900_000}
	patch.Notes = inventory.PatchSet[*string]{Value: db.Ptr("Price reduced; quad-motor AWD.")}
	patched, err := store.UpdateVehicle(ctx, rivianID, patch)
	if err != nil {
		log.Fatal(err)
	}
	assert(patched != nil && patched.PriceCents == 7_900_000 && patched.Notes != nil, "patched vehicle")

	clearPatch := db.DefaultVehiclePatch()
	clearPatch.Notes = inventory.PatchSet[*string]{Value: nil}
	cleared, err := store.UpdateVehicle(ctx, rivianID, clearPatch)
	if err != nil {
		log.Fatal(err)
	}
	assert(cleared != nil && cleared.Notes == nil && cleared.PriceCents == 7_900_000, "cleared notes")

	customerID := "00000000-0000-4000-8000-000000000299"
	createdID, err := store.CreateCustomer(ctx, customerID, "Morgan Lee", "morgan@example.com", db.Ptr("503-555-0177"))
	if err != nil {
		log.Fatal(err)
	}
	assert(createdID == customerID, "created customer id")

	err = store.ScheduleTestDrive(ctx, "00000000-0000-4000-8000-000000000399", rivianID, customerID, db.Ptr(int64(2)), "2026-02-03T18:00:00Z")
	if err != nil {
		log.Fatal(err)
	}
	drives, err := store.ListTestDrives(ctx, db.Ptr(int64(1)), db.Ptr("scheduled"))
	if err != nil {
		log.Fatal(err)
	}
	assert(len(drives) == 2 && drives[0].SalespersonName == nil && *drives[1].SalespersonName == "Devon Brooks", "scheduled drives")

	saleID := "00000000-0000-4000-8000-000000000499"
	if err := store.CompleteSale(ctx, saleID, rivianID, customerID, 2, 7_850_000); err != nil {
		log.Fatal(err)
	}
	dupErr := store.CompleteSale(ctx, "00000000-0000-4000-8000-000000000498", rivianID, customerID, 2, 7_850_000)
	assert(errors.Is(dupErr, db.ErrVehicleNotAvailable), "duplicate sale should fail")

	remainingDrives, err := store.ListTestDrives(ctx, db.Ptr(int64(1)), db.Ptr("scheduled"))
	if err != nil {
		log.Fatal(err)
	}
	assert(len(remainingDrives) == 0, "scheduled drives should be cancelled")

	// Staff dashboard: leaderboard and recent sales
	board, err := store.SalespersonLeaderboard(ctx, nil, true, sales.LeaderboardSortRevenueDesc)
	if err != nil {
		log.Fatal(err)
	}
	fmt.Println("\n== Active Salesperson Leaderboard ==")
	for _, row := range board {
		rev := "$0.00"
		if row.TotalRevenueCents != nil {
			rev = formatDollars(*row.TotalRevenueCents)
		}
		fmt.Printf("  %s (%s) — %d deal(s), %s\n", row.FullName, row.LocationName, row.DealsClosed, rev)
	}
	assert(len(board) == 3 && board[0].FullName == "Devon Brooks" && *board[0].TotalRevenueCents == 7_850_000, "leaderboard")

	recent, err := store.RecentSales(ctx, 5)
	if err != nil {
		log.Fatal(err)
	}
	assert(len(recent) == 2 && recent[0].SaleId == saleID, "recent sales")

	fmt.Println("\nAll checks passed.")
}
