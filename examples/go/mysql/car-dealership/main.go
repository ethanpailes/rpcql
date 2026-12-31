package main

import (
	"context"
	"crypto/rand"
	"database/sql"
	_ "embed"
	"errors"
	"fmt"
	"html/template"
	"log"
	"net/http"
	"os"
	"slices"
	"strconv"
	"strings"

	"example.com/car-dealership-mysql/internal/rpcql/inventory"
	"example.com/car-dealership-mysql/internal/rpcql/sales"
	"example.com/car-dealership-mysql/internal/rpcql/showroom"
)

//go:embed schema.sql
var schemaSQL string

//go:embed seed.sql
var seedSQL string

var templates = template.Must(template.New("").Funcs(template.FuncMap{
	"dollars": func(cents int64) string {
		rem := cents % 100
		if rem < 0 {
			rem = -rem
		}
		return fmt.Sprintf("$%d.%02d", cents/100, rem)
	},
	"optDollars": func(cents *int64) string {
		if cents == nil {
			return "$0.00"
		}
		rem := *cents % 100
		if rem < 0 {
			rem = -rem
		}
		return fmt.Sprintf("$%d.%02d", *cents/100, rem)
	},
	"optStr": func(value *string, fallback string) string {
		if value == nil {
			return fallback
		}
		return *value
	},
}).Parse(htmlTemplates))

const htmlTemplates = `
{{define "head"}}<!doctype html>
<html><head><meta charset="utf-8"><title>{{.}} — Car Dealership</title>
<style>
body { font-family: system-ui, sans-serif; max-width: 960px; margin: 1.5rem auto; padding: 0 1rem; line-height: 1.4; }
nav { margin-bottom: 1.5rem; border-bottom: 1px solid #ccc; padding-bottom: 0.5rem; }
nav a { margin-right: 1rem; }
table { border-collapse: collapse; width: 100%; margin: 1rem 0; }
th, td { border: 1px solid #ddd; padding: 0.4rem 0.6rem; text-align: left; }
form.inline > * { margin-right: 0.5rem; margin-bottom: 0.5rem; }
fieldset { margin: 1rem 0; }
label { display: inline-block; margin-right: 0.75rem; margin-bottom: 0.4rem; }
</style></head><body>
<nav><a href="/">Inventory</a><a href="/staff">Staff Dashboard</a></nav>
{{end}}

{{define "index"}}
{{template "head" "Inventory"}}
<h1>Inventory</h1>
<form class="inline" method="get" action="/">
  <select name="make">
    <option value="">All makes</option>
    {{range .Makes}}<option value="{{.Make}}" {{if eq $.SelectedMake .Make}}selected{{end}}>{{.Make}} ({{.VehicleCount}})</option>{{end}}
  </select>
  <select name="body_style">
    <option value="">All body styles</option>
    {{range .Styles}}<option value="{{.BodyStyle}}" {{if eq $.SelectedStyle .BodyStyle}}selected{{end}}>{{.BodyStyle}} ({{.VehicleCount}})</option>{{end}}
  </select>
  <select name="fuel">
    <option value="">All fuels</option>
    {{range .Fuels}}<option value="{{.}}" {{if eq $.SelectedFuel .}}selected{{end}}>{{.}}</option>{{end}}
  </select>
  <input type="number" name="max_price" placeholder="Max price ($)" value="{{.MaxPrice}}" min="0">
  <select name="location_id">
    <option value="">All locations</option>
    {{range .Locations}}<option value="{{.Id}}" {{if eq $.SelectedLocation (printf "%d" .Id)}}selected{{end}}>{{.Name}} ({{.AvailableVehicles}})</option>{{end}}
  </select>
  <select name="sort">
    <option value="featured" {{if eq .Sort "featured"}}selected{{end}}>Featured</option>
    <option value="price_asc" {{if eq .Sort "price_asc"}}selected{{end}}>Price: low to high</option>
    <option value="price_desc" {{if eq .Sort "price_desc"}}selected{{end}}>Price: high to low</option>
    <option value="year_desc" {{if eq .Sort "year_desc"}}selected{{end}}>Newest</option>
    <option value="mileage_asc" {{if eq .Sort "mileage_asc"}}selected{{end}}>Lowest mileage</option>
  </select>
  <button type="submit">Filter</button>
  <a href="/">Reset</a>
</form>

<table>
  <tr><th>Vehicle</th><th>Style</th><th>Fuel</th><th>Condition</th><th>Mileage</th><th>Price</th><th>Location</th></tr>
  {{range .Vehicles}}
  <tr>
    <td><a href="/vehicles/{{.Id}}">{{.Year}} {{.Make}} {{.Model}}</a>{{if .Featured}} ★{{end}}</td>
    <td>{{.BodyStyle}}</td><td>{{.Fuel}}</td><td>{{.Condition}}</td>
    <td>{{.Mileage}}</td><td>{{dollars .PriceCents}}</td><td>{{.LocationName}}</td>
  </tr>
  {{else}}
  <tr><td colspan="7">No matching vehicles.</td></tr>
  {{end}}
</table>

<h2>Locations</h2>
<ul>{{range .Locations}}<li>{{.Name}} — {{.City}}, {{.State}} ({{.Phone}}): {{.AvailableVehicles}} available</li>{{end}}</ul>
</body></html>
{{end}}

{{define "vehicle"}}
{{template "head" (printf "%d %s %s" .Year .Make .Model)}}
<h1>{{.Year}} {{.Make}} {{.Model}}</h1>
<p><strong>Status:</strong> {{.Status}} | <strong>Price:</strong> {{dollars .PriceCents}} | <strong>Mileage:</strong> {{.Mileage}} mi</p>
<p><strong>VIN:</strong> {{.Vin}} | <strong>Color:</strong> {{.Color}} | <strong>Condition:</strong> {{.Condition}} | <strong>Fuel:</strong> {{.Fuel}} | <strong>Style:</strong> {{.BodyStyle}}</p>
<p><strong>Notes:</strong> {{optStr .Notes "None"}}</p>
<p><strong>Location:</strong> {{.LocationName}}, {{.LocationCity}}, {{.LocationState}} ({{.LocationPhone}})</p>

<fieldset><legend>Update Listing</legend>
<form method="post" action="/vehicles/{{.Id}}/patch">
  <label>Price ($): <input type="number" name="price" placeholder="leave blank to keep"></label>
  <label>Notes: <input type="text" name="notes" placeholder="leave blank to keep"></label>
  <label><input type="checkbox" name="clear_notes" value="1"> Clear notes</label>
  <button type="submit">Save</button>
</form>
</fieldset>

{{if eq .Status "available"}}
<fieldset><legend>Book a Test Drive</legend>
<form method="post" action="/vehicles/{{.Id}}/test-drives">
  <label>Name: <input type="text" name="name" required></label>
  <label>Email: <input type="email" name="email" required></label>
  <label>Phone: <input type="text" name="phone"></label>
  <label>When (ISO): <input type="text" name="scheduled_for" value="2026-03-01T14:00:00Z" required></label>
  <button type="submit">Schedule</button>
</form>
</fieldset>

<fieldset><legend>Record Sale</legend>
<form method="post" action="/vehicles/{{.Id}}/sell">
  <label>Buyer Name: <input type="text" name="name" required></label>
  <label>Buyer Email: <input type="email" name="email" required></label>
  <label>Salesperson ID: <input type="number" name="salesperson_id" value="1" required></label>
  <label>Sale Price ($): <input type="number" name="sale_price" value="{{.PriceDollars}}" required></label>
  <button type="submit">Complete Sale</button>
</form>
</fieldset>
{{end}}
</body></html>
{{end}}

{{define "staff"}}
{{template "head" "Staff Dashboard"}}
<h1>Staff Dashboard</h1>

<h2>Scheduled Test Drives</h2>
<table>
  <tr><th>When</th><th>Vehicle</th><th>Customer</th><th>Location</th><th>Salesperson</th><th>Action</th></tr>
  {{range .Drives}}
  <tr>
    <td>{{.ScheduledFor}}</td>
    <td><a href="/vehicles/{{.VehicleId}}">{{.VehicleYear}} {{.Make}} {{.Model}}</a></td>
    <td>{{.CustomerName}} ({{.CustomerEmail}})</td>
    <td>{{.LocationName}}</td>
    <td>{{optStr .SalespersonName "unassigned"}}</td>
    <td><form method="post" action="/test-drives/{{.Id}}/delete"><button type="submit">Delete</button></form></td>
  </tr>
  {{else}}
  <tr><td colspan="6">No scheduled test drives.</td></tr>
  {{end}}
</table>

<h2>Salesperson Leaderboard</h2>
<p>Sort: <a href="/staff?sort=revenue">Revenue</a> | <a href="/staff?sort=deals">Deals</a> | <a href="/staff?sort=name">Name</a> |
{{if .ShowAll}}<a href="/staff?sort={{.Sort}}">Active only</a>{{else}}<a href="/staff?sort={{.Sort}}&all=1">Include inactive</a>{{end}}</p>
<table>
  <tr><th>Name</th><th>Location</th><th>Deals</th><th>Revenue</th></tr>
  {{range .Board}}
  <tr><td>{{.FullName}}</td><td>{{.LocationName}}</td><td>{{.DealsClosed}}</td><td>{{optDollars .TotalRevenueCents}}</td></tr>
  {{end}}
</table>

<h2>Recent Sales</h2>
<table>
  <tr><th>Sold At</th><th>Vehicle</th><th>Buyer</th><th>Salesperson</th><th>Price</th></tr>
  {{range .Sales}}
  <tr><td>{{.SoldAt}}</td><td>{{.Year}} {{.Make}} {{.Model}}</td><td>{{.CustomerName}}</td><td>{{.SalespersonName}}</td><td>{{dollars .SalePriceCents}}</td></tr>
  {{else}}
  <tr><td colspan="5">No sales yet.</td></tr>
  {{end}}
</table>

<h2>Import Makes</h2>
<form method="post" action="/makes/import"><textarea name="rows" rows="3" cols="32" placeholder="100,Rivian,USA&#10;101,Lucid,USA"></textarea><br><button type="submit">Import</button></form>
</body></html>
{{end}}
`

func newUUID() string {
	var raw [16]byte
	_, _ = rand.Read(raw[:])
	raw[6] = (raw[6] & 0x0f) | 0x40
	raw[8] = (raw[8] & 0x3f) | 0x80
	return fmt.Sprintf("%08x-%04x-%04x-%04x-%012x", raw[0:4], raw[4:6], raw[6:8], raw[8:10], raw[10:16])
}

func ptr[T any](value T) *T {
	return &value
}

func render(writer http.ResponseWriter, name string, data any) {
	writer.Header().Set("Content-Type", "text/html; charset=utf-8")
	if err := templates.ExecuteTemplate(writer, name, data); err != nil {
		log.Printf("template %s: %v", name, err)
	}
}

func newMux(db *sql.DB) *http.ServeMux {
	mux := http.NewServeMux()

	mux.HandleFunc("GET /{$}", func(writer http.ResponseWriter, req *http.Request) {
		reqCtx := req.Context()
		query := req.URL.Query()
		filter := inventory.InventoryFilter{Sort: inventory.InventorySortFeaturedFirst}
		if makeName := query.Get("make"); makeName != "" {
			filter.Makes = []string{makeName}
		}
		if style := query.Get("body_style"); style != "" {
			filter.BodyStyles = []string{style}
		}
		if fuel := query.Get("fuel"); fuel != "" {
			filter.FuelTypes = []string{fuel}
		}
		if maxPriceStr := query.Get("max_price"); maxPriceStr != "" {
			if dollars, parseErr := strconv.ParseInt(maxPriceStr, 10, 64); parseErr == nil {
				filter.MaxPriceCents = ptr(dollars * 100)
			}
		}
		if locStr := query.Get("location_id"); locStr != "" {
			if locID, parseErr := strconv.ParseInt(locStr, 10, 64); parseErr == nil {
				filter.LocationId = ptr(locID)
			}
		}
		sortKey := query.Get("sort")
		switch sortKey {
		case "price_asc":
			filter.Sort = inventory.InventorySortPriceAsc
		case "price_desc":
			filter.Sort = inventory.InventorySortPriceDesc
		case "year_desc":
			filter.Sort = inventory.InventorySortYearDesc
		case "mileage_asc":
			filter.Sort = inventory.InventorySortMileageAsc
		default:
			sortKey = "featured"
		}

		invClient := inventory.NewClient(db)
		vehicles, err := invClient.SearchInventory(reqCtx, filter)
		if err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		makes, err := invClient.CountsByMake(reqCtx, nil)
		if err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		styles, err := invClient.CountsByBodyStyle(reqCtx)
		if err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		locations, err := showroom.NewClient(db).ListLocations(reqCtx)
		if err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}

		render(writer, "index", map[string]any{
			"Vehicles":         vehicles,
			"Makes":            makes,
			"Styles":           styles,
			"Locations":        locations,
			"Fuels":            []string{"gasoline", "hybrid", "electric", "diesel"},
			"SelectedMake":     query.Get("make"),
			"SelectedStyle":    query.Get("body_style"),
			"SelectedFuel":     query.Get("fuel"),
			"MaxPrice":         query.Get("max_price"),
			"SelectedLocation": query.Get("location_id"),
			"Sort":             sortKey,
		})
	})

	mux.HandleFunc("GET /vehicles/{id}", func(writer http.ResponseWriter, req *http.Request) {
		rows, err := inventory.NewClient(db).GetVehicle(req.Context(), req.PathValue("id"))
		if err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		if len(rows) == 0 {
			http.NotFound(writer, req)
			return
		}
		render(writer, "vehicle", struct {
			inventory.GetVehicleRow
			PriceDollars int64
		}{
			GetVehicleRow: rows[0],
			PriceDollars:  rows[0].PriceCents / 100,
		})
	})

	mux.HandleFunc("POST /vehicles/{id}/patch", func(writer http.ResponseWriter, req *http.Request) {
		if err := req.ParseForm(); err != nil {
			http.Error(writer, err.Error(), http.StatusBadRequest)
			return
		}
		vehicleID := req.PathValue("id")
		patch := inventory.VehiclePatch{
			PriceCents: inventory.PatchKeep[int64]{},
			Mileage:    inventory.PatchKeep[int64]{},
			Featured:   inventory.PatchKeep[bool]{},
			Notes:      inventory.PatchKeep[*string]{},
		}
		if priceStr := strings.TrimSpace(req.FormValue("price")); priceStr != "" {
			dollars, err := strconv.ParseInt(priceStr, 10, 64)
			if err != nil {
				http.Error(writer, "invalid price", http.StatusBadRequest)
				return
			}
			patch.PriceCents = inventory.PatchSet[int64]{Value: dollars * 100}
		}
		if req.FormValue("clear_notes") == "1" {
			patch.Notes = inventory.PatchSet[*string]{Value: nil}
		} else if notes := strings.TrimSpace(req.FormValue("notes")); notes != "" {
			patch.Notes = inventory.PatchSet[*string]{Value: ptr(notes)}
		}
		if _, err := inventory.NewClient(db).UpdateVehicle(req.Context(), vehicleID, patch); err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		http.Redirect(writer, req, "/vehicles/"+vehicleID, http.StatusSeeOther)
	})

	mux.HandleFunc("POST /vehicles/{id}/test-drives", func(writer http.ResponseWriter, req *http.Request) {
		if err := req.ParseForm(); err != nil {
			http.Error(writer, err.Error(), http.StatusBadRequest)
			return
		}
		reqCtx := req.Context()
		vehicleID := req.PathValue("id")
		var phone *string
		if rawPhone := strings.TrimSpace(req.FormValue("phone")); rawPhone != "" {
			phone = ptr(rawPhone)
		}

		tx, err := db.BeginTx(reqCtx, nil)
		if err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		defer tx.Rollback()

		var one int
		err = tx.QueryRowContext(reqCtx, "SELECT 1 FROM vehicles WHERE id = ? AND status = 'available' FOR UPDATE", vehicleID).Scan(&one)
		if errors.Is(err, sql.ErrNoRows) {
			http.Error(writer, "vehicle is not available", http.StatusConflict)
			return
		}
		if err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		email := req.FormValue("email")
		showroomClient := showroom.NewClient(tx)
		if _, err := showroomClient.UpsertCustomer(reqCtx, newUUID(), req.FormValue("name"), email, phone); err != nil {
			http.Error(writer, err.Error(), http.StatusBadRequest)
			return
		}
		customers, err := showroomClient.GetCustomerByEmail(reqCtx, email)
		if err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		if len(customers) == 0 {
			http.Error(writer, "customer not found after upsert", http.StatusInternalServerError)
			return
		}
		customerID := customers[0].Id
		if _, err := showroomClient.InsertTestDrive(reqCtx, newUUID(), vehicleID, customerID, nil, req.FormValue("scheduled_for")); err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		if err := tx.Commit(); err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		http.Redirect(writer, req, "/staff", http.StatusSeeOther)
	})

	mux.HandleFunc("POST /vehicles/{id}/sell", func(writer http.ResponseWriter, req *http.Request) {
		if err := req.ParseForm(); err != nil {
			http.Error(writer, err.Error(), http.StatusBadRequest)
			return
		}
		reqCtx := req.Context()
		vehicleID := req.PathValue("id")
		salespersonID, err := strconv.ParseInt(req.FormValue("salesperson_id"), 10, 64)
		if err != nil {
			http.Error(writer, "invalid salesperson_id", http.StatusBadRequest)
			return
		}
		saleDollars, err := strconv.ParseInt(req.FormValue("sale_price"), 10, 64)
		if err != nil {
			http.Error(writer, "invalid sale_price", http.StatusBadRequest)
			return
		}

		tx, err := db.BeginTx(reqCtx, nil)
		if err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		defer tx.Rollback()

		updated, err := inventory.NewClient(tx).MarkVehicleSold(reqCtx, vehicleID)
		if err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		if updated == 0 {
			http.Error(writer, "vehicle is not available", http.StatusConflict)
			return
		}
		email := req.FormValue("email")
		showroomClient := showroom.NewClient(tx)
		if _, err := showroomClient.UpsertCustomer(reqCtx, newUUID(), req.FormValue("name"), email, nil); err != nil {
			http.Error(writer, err.Error(), http.StatusBadRequest)
			return
		}
		customers, err := showroomClient.GetCustomerByEmail(reqCtx, email)
		if err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		if len(customers) == 0 {
			http.Error(writer, "customer not found after upsert", http.StatusInternalServerError)
			return
		}
		customerID := customers[0].Id
		if _, err := sales.NewClient(tx).RecordSale(reqCtx, newUUID(), vehicleID, customerID, salespersonID, saleDollars*100); err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		if _, err := showroomClient.CancelScheduledTestDrives(reqCtx, vehicleID); err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		if err := tx.Commit(); err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		http.Redirect(writer, req, "/staff", http.StatusSeeOther)
	})

	mux.HandleFunc("POST /test-drives/{id}/delete", func(writer http.ResponseWriter, req *http.Request) {
		if _, err := showroom.NewClient(db).DeleteTestDrive(req.Context(), req.PathValue("id")); err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		http.Redirect(writer, req, "/staff", http.StatusSeeOther)
	})

	mux.HandleFunc("POST /makes/import", func(writer http.ResponseWriter, req *http.Request) {
		if err := req.ParseForm(); err != nil {
			http.Error(writer, err.Error(), http.StatusBadRequest)
			return
		}
		rows := []inventory.NewMake{}
		for _, rawLine := range strings.Split(req.FormValue("rows"), "\n") {
			trimmed := strings.TrimSpace(rawLine)
			if trimmed == "" {
				continue
			}
			parts := strings.Split(trimmed, ",")
			if len(parts) != 3 {
				http.Error(writer, "invalid row: expected id,name,country", http.StatusBadRequest)
				return
			}
			makeID, err := strconv.ParseInt(strings.TrimSpace(parts[0]), 10, 64)
			if err != nil {
				http.Error(writer, "invalid make id", http.StatusBadRequest)
				return
			}
			name := strings.TrimSpace(parts[1])
			country := strings.TrimSpace(parts[2])
			if name == "" || country == "" {
				http.Error(writer, "invalid row: name and country are required", http.StatusBadRequest)
				return
			}
			rows = append(rows, inventory.NewMake{Id: makeID, Name: name, Country: country})
		}
		if _, err := inventory.NewClient(db).ImportMakes(req.Context(), rows); err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		http.Redirect(writer, req, "/staff", http.StatusSeeOther)
	})

	mux.HandleFunc("GET /staff", func(writer http.ResponseWriter, req *http.Request) {
		reqCtx := req.Context()
		query := req.URL.Query()
		showAll := query.Get("all") == "1"
		sortKey := query.Get("sort")
		sortOrder := sales.LeaderboardSortRevenueDesc
		switch sortKey {
		case "deals":
			sortOrder = sales.LeaderboardSortDealsDesc
		case "name":
			sortOrder = sales.LeaderboardSortNameAsc
		default:
			sortKey = "revenue"
		}

		drives, err := showroom.NewClient(db).ListTestDrives(reqCtx, nil, ptr("scheduled"))
		if err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		salesClient := sales.NewClient(db)
		board, err := salesClient.SalespersonLeaderboard(reqCtx, nil, !showAll, sortOrder)
		if err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		recent, err := salesClient.RecentSales(reqCtx, 10)
		if err != nil {
			http.Error(writer, err.Error(), http.StatusInternalServerError)
			return
		}
		render(writer, "staff", map[string]any{
			"Drives":  drives,
			"Board":   board,
			"Sales":   recent,
			"Sort":    sortKey,
			"ShowAll": showAll,
		})
	})

	return mux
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

	addr := os.Getenv("ADDR")
	if addr == "" {
		addr = "127.0.0.1:8080"
	}
	fmt.Printf("Listening on http://%s\n", addr)
	log.Fatal(http.ListenAndServe(addr, newMux(db)))
}
