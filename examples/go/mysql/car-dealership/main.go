package main

import (
	"context"
	"database/sql"
	_ "embed"
	"fmt"
	"log"
	"os"
	"slices"

	"example.com/car-dealership-mysql/internal/rpcql/inventory"
	"example.com/car-dealership-mysql/internal/rpcql/sales"
	"example.com/car-dealership-mysql/internal/rpcql/showroom"
)

//go:embed schema.sql
var schemaSQL string

//go:embed seed.sql
var seedSQL string

func ptr[Value any](value Value) *Value {
	return &value
}

func formatDollars(cents int64) string {
	remainder := cents % 100
	if remainder < 0 {
		remainder = -remainder
	}
	return fmt.Sprintf("$%d.%02d", cents/100, remainder)
}

func formatOptDollars(cents *int64) string {
	if cents == nil {
		return "none"
	}
	return formatDollars(*cents)
}

func main() {
	ctx := context.Background()
	setup := slices.Contains(os.Args[1:], "--setup")
	dsn := os.Getenv("DATABASE_URL")
	if dsn == "" {
		dsn = "root@tcp(127.0.0.1:3306)/car_dealership?multiStatements=true"
	}

	db, err := sql.Open("mysql", dsn)
	if err != nil {
		log.Fatal(err)
	}
	defer db.Close()

	if setup {
		for _, script := range []string{schemaSQL, seedSQL} {
			if _, err := db.ExecContext(ctx, script); err != nil {
				log.Fatal(err)
			}
		}
	}
	if err := inventory.NewClient(db).VerifySchema(ctx); err != nil {
		log.Fatal(err)
	}
	if err := showroom.NewClient(db).VerifySchema(ctx); err != nil {
		log.Fatal(err)
	}
	if err := sales.NewClient(db).VerifySchema(ctx); err != nil {
		log.Fatal(err)
	}

	runDemo(ctx, NewDealershipService(db))
}

func runDemo(baseCtx context.Context, service *DealershipService) {
	requestSeq := 0
	nextCtx := func() Context {
		requestSeq++
		return NewRPCContext(baseCtx, fmt.Sprintf("req-%02d", requestSeq))
	}

	// Search available inventory ordered by ascending price.
	searchCtx := nextCtx()
	searchResp, searchCode, err := Invoke(searchCtx, "SearchInventory", func(rpcCtx Context) (SearchInventoryResponse, error) {
		return service.SearchInventory(rpcCtx, SearchInventoryRequest{
			Filter: inventory.InventoryFilter{Sort: inventory.InventorySortPriceAsc},
		})
	})
	if err != nil {
		log.Fatalf("[%s] SearchInventory -> %s: %v", searchCtx.RequestID, searchCode, err)
	}
	fmt.Printf("[%s] SearchInventory -> %s (%d available vehicles)\n", searchCtx.RequestID, searchCode, len(searchResp.Vehicles))

	// Fetch composite catalog overview with make/body-style counts and featured pick.
	overviewCtx := nextCtx()
	overviewResp, overviewCode, err := Invoke(overviewCtx, "GetCatalogOverview", func(rpcCtx Context) (GetCatalogOverviewResponse, error) {
		return service.GetCatalogOverview(rpcCtx, GetCatalogOverviewRequest{})
	})
	if err != nil {
		log.Fatalf("[%s] GetCatalogOverview -> %s: %v", overviewCtx.RequestID, overviewCode, err)
	}
	featuredSummary := "none"
	if pick := overviewResp.Overview.FeaturedPick; pick != nil {
		featuredSummary = fmt.Sprintf("%d %s %s (%s)", pick.Year, pick.Make, pick.Model, formatDollars(pick.PriceCents))
	}
	fmt.Printf("[%s] GetCatalogOverview -> %s (%d makes, %d body styles, featured=%s)\n",
		overviewCtx.RequestID, overviewCode, len(overviewResp.Overview.Makes), len(overviewResp.Overview.BodyStyles), featuredSummary)

	// Fetch price-ranked inventory using chained window functions.
	rankedCtx := nextCtx()
	rankedResp, rankedCode, err := Invoke(rankedCtx, "GetPriceRankedInventory", func(rpcCtx Context) (GetPriceRankedInventoryResponse, error) {
		return service.GetPriceRankedInventory(rpcCtx, GetPriceRankedInventoryRequest{})
	})
	if err != nil {
		log.Fatalf("[%s] GetPriceRankedInventory -> %s: %v", rankedCtx.RequestID, rankedCode, err)
	}
	fmt.Printf("[%s] GetPriceRankedInventory -> %s (%d rows)\n", rankedCtx.RequestID, rankedCode, len(rankedResp.Vehicles))
	for _, row := range rankedResp.Vehicles {
		fmt.Printf("    %s #%d: %d %s %s (prev=%s, running=%s)\n",
			row.Make, row.RankInMake, row.Year, row.Model, formatDollars(row.PriceCents),
			formatOptDollars(row.PrevPriceCents), formatOptDollars(row.RunningMakeTotalCents))
	}

	// Look up an existing vehicle and a missing vehicle.
	vehicleHitCtx := nextCtx()
	vehicleHitResp, vehicleHitCode, err := Invoke(vehicleHitCtx, "GetVehicle", func(rpcCtx Context) (GetVehicleResponse, error) {
		return service.GetVehicle(rpcCtx, GetVehicleRequest{VehicleID: "00000000-0000-4000-8000-000000000101"})
	})
	if err != nil {
		log.Fatalf("[%s] GetVehicle -> %s: %v", vehicleHitCtx.RequestID, vehicleHitCode, err)
	}
	fmt.Printf("[%s] GetVehicle(hit) -> %s (%d %s %s, %s, %s)\n",
		vehicleHitCtx.RequestID, vehicleHitCode, vehicleHitResp.Vehicle.Year,
		vehicleHitResp.Vehicle.Make, vehicleHitResp.Vehicle.Model,
		formatDollars(vehicleHitResp.Vehicle.PriceCents), vehicleHitResp.Vehicle.LocationName)

	vehicleMissCtx := nextCtx()
	_, vehicleMissCode, vehicleMissErr := Invoke(vehicleMissCtx, "GetVehicle", func(rpcCtx Context) (GetVehicleResponse, error) {
		return service.GetVehicle(rpcCtx, GetVehicleRequest{VehicleID: "00000000-0000-4000-8000-000000000999"})
	})
	if vehicleMissCode != CodeNotFound {
		log.Fatalf("[%s] GetVehicle(miss) expected %s, got %s: %v", vehicleMissCtx.RequestID, CodeNotFound, vehicleMissCode, vehicleMissErr)
	}
	fmt.Printf("[%s] GetVehicle(miss) -> %s (%v)\n", vehicleMissCtx.RequestID, vehicleMissCode, vehicleMissErr)

	// Look up an existing location and a missing location.
	locHitCtx := nextCtx()
	locHitResp, locHitCode, err := Invoke(locHitCtx, "GetLocation", func(rpcCtx Context) (GetLocationResponse, error) {
		return service.GetLocation(rpcCtx, GetLocationRequest{LocationID: 1})
	})
	if err != nil {
		log.Fatalf("[%s] GetLocation -> %s: %v", locHitCtx.RequestID, locHitCode, err)
	}
	fmt.Printf("[%s] GetLocation(hit) -> %s (%s, %s, %s)\n",
		locHitCtx.RequestID, locHitCode, locHitResp.Location.Name, locHitResp.Location.City, locHitResp.Location.State)

	locMissCtx := nextCtx()
	_, locMissCode, locMissErr := Invoke(locMissCtx, "GetLocation", func(rpcCtx Context) (GetLocationResponse, error) {
		return service.GetLocation(rpcCtx, GetLocationRequest{LocationID: 999})
	})
	if locMissCode != CodeNotFound {
		log.Fatalf("[%s] GetLocation(miss) expected %s, got %s: %v", locMissCtx.RequestID, CodeNotFound, locMissCode, locMissErr)
	}
	fmt.Printf("[%s] GetLocation(miss) -> %s (%v)\n", locMissCtx.RequestID, locMissCode, locMissErr)

	// List all dealership locations with available vehicle counts.
	listLocCtx := nextCtx()
	listLocResp, listLocCode, err := Invoke(listLocCtx, "ListLocations", func(rpcCtx Context) (ListLocationsResponse, error) {
		return service.ListLocations(rpcCtx, ListLocationsRequest{})
	})
	if err != nil {
		log.Fatalf("[%s] ListLocations -> %s: %v", listLocCtx.RequestID, listLocCode, err)
	}
	fmt.Printf("[%s] ListLocations -> %s (%d locations)\n", listLocCtx.RequestID, listLocCode, len(listLocResp.Locations))

	// Partially update a vehicle using Patch.
	updateCtx := nextCtx()
	updateResp, updateCode, err := Invoke(updateCtx, "UpdateVehicle", func(rpcCtx Context) (UpdateVehicleResponse, error) {
		return service.UpdateVehicle(rpcCtx, UpdateVehicleRequest{
			VehicleID: "00000000-0000-4000-8000-000000000101",
			Patch: inventory.VehiclePatch{
				PriceCents: inventory.PatchSet[int64]{Value: 3090000},
				Notes:      inventory.PatchSet[*string]{Value: ptr("Manager special with winter tires.")},
			},
		})
	})
	if err != nil {
		log.Fatalf("[%s] UpdateVehicle -> %s: %v", updateCtx.RequestID, updateCode, err)
	}
	fmt.Printf("[%s] UpdateVehicle -> %s (updated_rows=%d)\n",
		updateCtx.RequestID, updateCode, updateResp.UpdatedRows)

	// Bulk-import makes with conflict handling (Toyota already exists).
	importCtx := nextCtx()
	importResp, importCode, err := Invoke(importCtx, "ImportMakes", func(rpcCtx Context) (ImportMakesResponse, error) {
		return service.ImportMakes(rpcCtx, ImportMakesRequest{
			Makes: []inventory.NewMake{
				{Id: 100, Name: "Lucid", Country: "USA"},
				{Id: 101, Name: "Toyota", Country: "Japan"},
			},
		})
	})
	if err != nil {
		log.Fatalf("[%s] ImportMakes -> %s: %v", importCtx.RequestID, importCode, err)
	}
	fmt.Printf("[%s] ImportMakes -> %s (inserted=%d)\n", importCtx.RequestID, importCode, importResp.InsertedCount)

	// Book a test drive transactionally, then cancel it.
	bookCtx := nextCtx()
	bookResp, bookCode, err := Invoke(bookCtx, "BookTestDrive", func(rpcCtx Context) (BookTestDriveResponse, error) {
		return service.BookTestDrive(rpcCtx, BookTestDriveRequest{
			VehicleID:     "00000000-0000-4000-8000-000000000102",
			CustomerName:  "Casey Morgan",
			CustomerEmail: "casey@example.com",
			CustomerPhone: ptr("503-555-0177"),
			ScheduledFor:  "2026-03-10T16:00:00Z",
		})
	})
	if err != nil {
		log.Fatalf("[%s] BookTestDrive -> %s: %v", bookCtx.RequestID, bookCode, err)
	}
	fmt.Printf("[%s] BookTestDrive -> %s (test_drive=%s, customer=%s)\n",
		bookCtx.RequestID, bookCode, bookResp.TestDriveID, bookResp.CustomerID)

	cancelCtx := nextCtx()
	cancelResp, cancelCode, err := Invoke(cancelCtx, "CancelTestDrive", func(rpcCtx Context) (CancelTestDriveResponse, error) {
		return service.CancelTestDrive(rpcCtx, CancelTestDriveRequest{TestDriveID: bookResp.TestDriveID})
	})
	if err != nil {
		log.Fatalf("[%s] CancelTestDrive -> %s: %v", cancelCtx.RequestID, cancelCode, err)
	}
	fmt.Printf("[%s] CancelTestDrive -> %s (deleted=%d)\n", cancelCtx.RequestID, cancelCode, cancelResp.DeletedCount)

	// Record a sale transactionally, cancelling the seeded test drive on the Rivian R1S.
	saleCtx := nextCtx()
	saleResp, saleCode, err := Invoke(saleCtx, "RecordSale", func(rpcCtx Context) (RecordSaleResponse, error) {
		return service.RecordSale(rpcCtx, RecordSaleRequest{
			VehicleID:      "00000000-0000-4000-8000-000000000105",
			BuyerName:      "Jordan Taylor",
			BuyerEmail:     "jordan@example.com",
			SalespersonID:  1,
			SalePriceCents: 7850000,
		})
	})
	if err != nil {
		log.Fatalf("[%s] RecordSale -> %s: %v", saleCtx.RequestID, saleCode, err)
	}
	fmt.Printf("[%s] RecordSale -> %s (sale=%s, cancelled_drives=%d)\n",
		saleCtx.RequestID, saleCode, saleResp.SaleID, saleResp.CancelledTestDrives)

	// Fetch the sales dashboard backed by inline `schema::` references.
	dashCtx := nextCtx()
	dashResp, dashCode, err := Invoke(dashCtx, "GetSalesDashboard", func(rpcCtx Context) (GetSalesDashboardResponse, error) {
		return service.GetSalesDashboard(rpcCtx, GetSalesDashboardRequest{
			ActiveOnly:  true,
			Sort:        sales.LeaderboardSortRevenueDesc,
			RecentLimit: 5,
		})
	})
	if err != nil {
		log.Fatalf("[%s] GetSalesDashboard -> %s: %v", dashCtx.RequestID, dashCode, err)
	}
	topSeller := "none"
	if len(dashResp.Leaderboard) > 0 {
		leader := dashResp.Leaderboard[0]
		topSeller = fmt.Sprintf("%s (%d deals, %s)", leader.FullName, leader.DealsClosed, formatOptDollars(leader.TotalRevenueCents))
	}
	fmt.Printf("[%s] GetSalesDashboard -> %s (top=%s, recent_sales=%d)\n",
		dashCtx.RequestID, dashCode, topSeller, len(dashResp.RecentSales))
}
