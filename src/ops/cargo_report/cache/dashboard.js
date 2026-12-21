"use strict";

const byId = id => document.getElementById(id);
const report = JSON.parse(byId("report").textContent);
const totals = report.totals;

function element(tag, text) {
    const node = document.createElement(tag);
    node.textContent = text;
    return node;
}

const number = new Intl.NumberFormat("en", { maximumFractionDigits: 2 });
const count = number.format;

function duration(us) {
    if (Math.abs(us) < 1000) return count(us) + " µs";
    if (Math.abs(us) < 1e6) return count(us / 1000) + " ms";
    if (Math.abs(us) < 60e6) return count(us / 1e6) + " s";
    return count(us / 60e6) + " min";
}

function bytes(value) {
    if (value == null) return "Unavailable";
    for (const unit of ["B", "KiB", "MiB", "GiB", "TiB"]) {
        if (value < 1024) return count(value) + " " + unit;
        value /= 1024;
    }
    return count(value) + " PiB";
}

function metrics(id, entries) {
    for (const [label, value] of Object.entries(entries)) {
        const pair = document.createElement("div");
        pair.append(element("dt", label), element("dd", value));
        byId(id).append(pair);
    }
}

byId("window").textContent = report.days + (report.days === 1 ? " day" : " days");
const notices = [];
if (!totals.runs) notices.push("No recorded runs in this period.");
if (report.skipped) notices.push("Skipped records: " + count(report.skipped));
if (totals.dropped) notices.push("Dropped observations: " + count(totals.dropped));
if (notices.length) {
    byId("notice").hidden = false;
    byId("notice").textContent = notices.join(" · ");
}

const eligible = totals.installed + totals.misses;
const attempts = eligible + totals.bypassed + totals.undecided;
const rate = n => n ? count(100 * totals.installed / n) + "%" : "—";
metrics("overview", {
    "Runs": count(totals.runs),
    "Failed runs": count(totals.failed_runs),
    "Fresh": count(totals.fresh),
    "Restored": count(totals.installed),
    "Skipped prerequisites": count(totals.skipped_prerequisites),
    "Misses": count(totals.misses),
    "Bypassed": count(totals.bypassed),
    "Eligible hit rate": rate(eligible),
    "Non-fresh reuse": rate(attempts),
    "Matched imports": count(totals.imported),
    "Other worktree": count(totals.other_worktree),
    "Restored bytes": bytes(totals.restored_bytes),
    "Measured child CPU": totals.cpu_samples ? duration(totals.cpu_us) : "—",
    "Summed run time": duration(totals.elapsed_us),
    "Restore time": duration(totals.restore_us),
    "Record time": duration(totals.record_us),
    "Lease wait": duration(totals.lease_wait_us),
    "Read": bytes(totals.bytes_read),
    "Written": bytes(totals.bytes_written),
});

// A matching text view is always available under Day in the breakdown.
function trend(days) {
    if (!days.length) return;
    const target = byId("trend");
    const series = { fresh: "Fresh", installed: "Restored", misses: "Misses" };
    const maximum = days.reduce((max, day) => Math.max(max,
        day.totals.fresh + day.totals.installed + day.totals.misses), 1);
    const legend = element("p", "Daily units · " + days[0].name + " – " + days.at(-1).name);
    for (const [key, label] of Object.entries(series)) {
        const swatch = element("span", label);
        swatch.className = key;
        legend.append(swatch);
    }
    const svg = name => document.createElementNS("http://www.w3.org/2000/svg", name);
    const chart = svg("svg");
    chart.setAttribute("viewBox", "0 0 " + days.length + " 100");
    chart.setAttribute("preserveAspectRatio", "none");
    chart.setAttribute("aria-hidden", "true");
    days.forEach(({ name, totals }, index) => {
        let y = 100;
        for (const [key, label] of Object.entries(series)) {
            const height = 100 * totals[key] / maximum;
            y -= height;
            const bar = svg("rect");
            bar.setAttribute("class", key);
            bar.setAttribute("x", index + 0.08);
            bar.setAttribute("y", y);
            bar.setAttribute("width", 0.84);
            bar.setAttribute("height", height);
            const title = svg("title");
            title.textContent = name + " · " + label + ": " + count(totals[key]);
            bar.append(title);
            chart.append(bar);
        }
    });
    target.append(legend, chart);
}
trend([...report.daily].sort((a, b) => a.name.localeCompare(b.name)));

const view = byId("view");
const filter = byId("filter");
view.options[0].textContent = report.group_by;
let sortKey = "misses";
let ascending = false;

function breakdown() {
    const columns = [
        ["name", view.selectedOptions[0].textContent],
        ["misses", "Misses"],
        ["installed", "Restored"],
        ["fresh", "Fresh"],
        ["bypassed", "Bypassed"],
        ["undecided", "Undecided"],
        ["command_us", "Command time", duration],
        ["cpu_us", "CPU time", duration],
        ["cpu_samples", "CPU samples"],
        ["peak_rss", "Peak RSS", bytes],
        ["restore_us", "Restore time", duration],
        ["record_us", "Record time", duration],
        ["lease_wait_us", "Lease wait", duration],
        ["restored_bytes", "Restored bytes", bytes],
        ["imported", "Imported"],
        ["other_worktree", "Other worktree"],
    ];
    if (report.estimates) {
        columns.splice(9, 0, ["estimated_gross_cpu_us", "Est. CPU avoided", duration]);
    }
    if (view.value === "daily" || (view.value === "groups"
        && !["mode", "package"].includes(report.group_by))) {
        columns.splice(1, 0, ["runs", "Runs"], ["failed_runs", "Failures"],
            ["elapsed_us", "Elapsed", duration]);
        columns.push(["bytes_read", "Read", bytes], ["bytes_written", "Written", bytes],
            ["source_hits", "Source hits"], ["source_misses", "Source misses"]);
    }

    const head = byId("columns");
    head.replaceChildren();
    for (const [key, label] of columns) {
        const cell = document.createElement("th");
        cell.scope = "col";
        const button = element("button", label);
        button.onclick = () => {
            ascending = key === sortKey ? !ascending : key === "name";
            sortKey = key;
            breakdown();
            head.querySelector("[aria-sort] button").focus();
        };
        if (key === sortKey) cell.setAttribute("aria-sort", ascending ? "ascending" : "descending");
        cell.append(button);
        head.append(cell);
    }

    const query = filter.value.toLowerCase();
    const rows = report[view.value].filter(row => row.name.toLowerCase().includes(query));
    rows.sort((a, b) => {
        const order = sortKey === "name" ? a.name.localeCompare(b.name)
            : a.totals[sortKey] - b.totals[sortKey];
        return ascending ? order : -order;
    });
    byId("status").textContent = count(rows.length)
        + (rows.length === 1 ? " row" : " rows") + " · Select a heading to sort";
    const body = byId("rows");
    body.replaceChildren();
    for (const { name, totals } of rows) {
        const row = body.insertRow();
        for (const [key, , format = count] of columns) {
            if (key === "name") {
                const heading = element("th", name);
                heading.scope = "row";
                row.append(heading);
            } else {
                const missing = (key === "cpu_us" && !totals.cpu_samples)
                    || (key === "estimated_gross_cpu_us" && !totals.matched_cpu_jobs)
                    || (key === "peak_rss" && !totals.rss_samples);
                row.insertCell().textContent = missing
                    ? "—" : format(totals[key]);
            }
        }
    }
}
filter.oninput = breakdown;
view.onchange = () => {
    filter.value = "";
    sortKey = view.value === "daily" ? "name" : "misses";
    ascending = false;
    breakdown();
};
breakdown();

if (report.estimates) {
    const e = report.estimates;
    const range = estimate => estimate
        ? [estimate.low, estimate.median, estimate.high].map(duration).join(" / ")
        : "Unavailable";
    byId("model").hidden = false;
    metrics("savings", {
        "Estimated elapsed savings": range(e.elapsed_us),
        "Gross CPU avoided": range(e.cpu_us),
    });
    byId("coverage").textContent = count(e.modeled_runs) + " modeled runs · "
        + count(e.restored) + " restores · " + count(e.wall_matches) + " wall matches ("
        + count(e.single_wall_matches) + " single samples) · "
        + count(e.cpu_matches) + " CPU matches (" + count(e.single_cpu_matches) + " single samples). "
        + "Measured graph span " + duration(e.measured_graph_us) + " · replay baseline "
        + duration(e.baseline_us) + " · absolute error sum " + duration(e.absolute_error_us) + ".";
}

if (report.storage) {
    const snapshot = report.storage;
    const store = snapshot.storage;
    byId("store").hidden = false;
    metrics("space", {
        "Content": bytes(store.content_bytes),
        "Allocated": bytes(snapshot.allocated_content_bytes),
        "Referenced": bytes(snapshot.referenced_content_bytes),
        "Unique referenced": bytes(snapshot.unique_referenced_content_bytes),
        "Objects": count(store.objects),
        "Manifests": count(store.manifests),
        "Pending uploads": count(store.pending_uploads),
        "Missing records": count(snapshot.missing_records),
    });
}
if (report.health && Object.keys(report.health).length) {
    byId("diagnostics").hidden = false;
    byId("health-coverage").textContent = "Recorded in " + count(report.health_runs)
        + " of " + count(totals.runs) + " runs. A damaged record may be seen more than once.";
    metrics("health", Object.fromEntries(Object.entries(report.health).map(([key, value]) =>
        [key.replaceAll("_", " "), key.endsWith("_bytes") ? bytes(value) : count(value)])));
}
