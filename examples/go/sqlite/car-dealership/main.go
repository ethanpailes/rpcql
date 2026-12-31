package main

import (
	_ "embed"
	"errors"
	"fmt"
	"log"
	"os"
	"slices"

	"example.com/car-dealership-sqlite/internal/db"
	"example.com/car-dealership-sqlite/internal/rpcql/inventory"
	"example.com/car-dealership-sqlite/internal/rpcql/sales"
	"github.com/rpcql/rpcql/go/rpcqlsqlite"
)

//go:embed schema.sql
var schemaSQL string

//go:embed seed.sql
var seedSQL string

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
	setupFlag := slices.Contains(os.Args[1:], "--setup")
	dbPath := os.Getenv("DATABASE_PATH")
	shouldSetup := setupFlag
	if dbPath == "" {
		dbPath = ":memory:"
		shouldSetup = true
	}

	conn, err := rpcqlsqlite.Open(dbPath)
	if err != nil {
		log.Fatal(err)
	}
	defer conn.Close()

	store, err := db.New(conn)
	if err != nil {
		log.Fatal(err)
	}
	if shouldSetup {
		if err := store.ExecBatch(schemaSQL); err != nil {
			log.Fatal(err)
		}
		if err := store.ExecBatch(seedSQL); err != nil {
			log.Fatal(err)
		}
		fmt.Println("Applied schema.sql and seed.sql.")
		fmt.Println()
	}

	// Homepage: dealership locations and category counts
	locations, err := store.ListLocations()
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

	makes, err := store.CountsByMake(nil)
	if err != nil {
		log.Fatal(err)
	}
	fmt.Println("\n== Counts by Make ==")
	for _, makeCount := range makes {
		minPrice, maxPrice := int64(0), int64(0)
		if makeCount.MinPriceCents != nil {
			minPrice = *makeCount.MinPriceCents
		}
		if makeCount.MaxPriceCents != nil {
			maxPrice = *makeCount.MaxPriceCents
		}
		fmt.Printf("  %s: %d (%s - %s)\n", makeCount.Make, makeCount.VehicleCount, formatDollars(minPrice), formatDollars(maxPrice))
	}

	styles, err := store.CountsByBodyStyle()
	if err != nil {
		log.Fatal(err)
	}
	fmt.Println("\n== Counts by Body Style ==")
	for _, styleCount := range styles {
		fmt.Printf("  %s: %d\n", styleCount.BodyStyle, styleCount.VehicleCount)
	}

	// Public inventory search
	allAvailable, err := store.SearchInventory(db.DefaultInventoryFilter())
	if err != nil {
		log.Fatal(err)
	}
	fmt.Printf("\n== All Available Vehicles (%d) ==\n", len(allAvailable))
	for _, vehicle := range allAvailable {
		star := ""
		if vehicle.Featured {
			star = " *"
		}
		fmt.Printf("  %d %s %s [%s] — %s (%d mi) @ %s%s\n",
			vehicle.Year, vehicle.Make, vehicle.Model, vehicle.Fuel,
			formatDollars(vehicle.PriceCents), vehicle.Mileage, vehicle.LocationName, star)
	}
	assert(len(allAvailable) == 5, "expected 5 available vehicles")
	assert(allAvailable[0].Featured, "first vehicle should be featured")

	filter := db.DefaultInventoryFilter()
	filter.Makes = []string{"Toyota", "Honda"}
	filter.MaxPriceCents = db.Ptr(int64(3_100_000))
	filter.Sort = inventory.InventorySortPriceAsc
	filtered, err := store.SearchInventory(filter)
	if err != nil {
		log.Fatal(err)
	}
	assert(len(filtered) == 2 && filtered[0].Model == "Civic" && filtered[1].Model == "RAV4", "filtered search")

	// Vehicle detail page
	rivianID := "00000000-0000-4000-8000-000000000105"
	detail, err := store.GetVehicle(rivianID)
	if err != nil {
		log.Fatal(err)
	}
	assert(detail != nil && detail.Status == "available", "rivian should be available")

	// Write flow: patch vehicle, create customer, schedule test drive, complete sale
	patch := db.DefaultVehiclePatch()
	patch.PriceCents = inventory.PatchSet[int64]{Value: 7_900_000}
	patch.Notes = inventory.PatchSet[*string]{Value: db.Ptr("Price reduced; quad-motor AWD.")}
	patched, err := store.UpdateVehicle(rivianID, patch)
	if err != nil {
		log.Fatal(err)
	}
	assert(patched != nil && patched.PriceCents == 7_900_000 && patched.Notes != nil, "patched vehicle")

	clearPatch := db.DefaultVehiclePatch()
	clearPatch.Notes = inventory.PatchSet[*string]{Value: nil}
	cleared, err := store.UpdateVehicle(rivianID, clearPatch)
	if err != nil {
		log.Fatal(err)
	}
	assert(cleared != nil && cleared.Notes == nil && cleared.PriceCents == 7_900_000, "cleared notes")

	customerID := "00000000-0000-4000-8000-000000000299"
	createdID, err := store.CreateCustomer(customerID, "Morgan Lee", "morgan@example.com", db.Ptr("503-555-0177"))
	if err != nil {
		log.Fatal(err)
	}
	assert(createdID == customerID, "created customer id")

	err = store.ScheduleTestDrive("00000000-0000-4000-8000-000000000399", rivianID, customerID, db.Ptr(int64(2)), "2026-02-03T18:00:00Z")
	if err != nil {
		log.Fatal(err)
	}
	drives, err := store.ListTestDrives(db.Ptr(int64(1)), db.Ptr("scheduled"))
	if err != nil {
		log.Fatal(err)
	}
	assert(len(drives) == 2 && drives[0].SalespersonName == nil && *drives[1].SalespersonName == "Devon Brooks", "scheduled drives")

	saleID := "00000000-0000-4000-8000-000000000499"
	if err := store.CompleteSale(saleID, rivianID, customerID, 2, 7_850_000); err != nil {
		log.Fatal(err)
	}
	dupErr := store.CompleteSale("00000000-0000-4000-8000-000000000498", rivianID, customerID, 2, 7_850_000)
	assert(errors.Is(dupErr, db.ErrVehicleNotAvailable), "duplicate sale should fail")

	remainingDrives, err := store.ListTestDrives(db.Ptr(int64(1)), db.Ptr("scheduled"))
	if err != nil {
		log.Fatal(err)
	}
	assert(len(remainingDrives) == 0, "scheduled drives should be cancelled")

	// Staff dashboard: leaderboard and recent sales
	board, err := store.SalespersonLeaderboard(nil, true, sales.LeaderboardSortRevenueDesc)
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

	recent, err := store.RecentSales(5)
	if err != nil {
		log.Fatal(err)
	}
	assert(len(recent) == 2 && recent[0].SaleId == saleID, "recent sales")

	fmt.Println("\nAll checks passed.")
}
