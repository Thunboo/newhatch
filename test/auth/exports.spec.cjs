const { test, expect } = require("@playwright/test");

test("source export form, live progress, large file download and removal", async ({ page }) => {
  let job = null;
  let input;
  let downloadAvailable = true;
  await page.route("**/api/**", async route => {
    const { pathname } = new URL(route.request().url());
    const method = route.request().method();
    if (pathname === "/api/auth/me") return route.fulfill({ json: { authenticated: true, username: "team" } });
    if (pathname === "/api/sources") return route.fulfill({ json: [
      { id: 1, name: "First", port: 80, enabled: true }, { id: 2, name: "Web", port: 8080, enabled: false },
    ] });
    if (pathname === "/api/collectors") return route.fulfill({ json: { mode: "local", collectors: [] } });
    if (pathname === "/api/payload-search/limits") return route.fulfill({ json: { max_terms: 10, max_term_chars: 128 } });
    if (pathname === "/api/exports" && method === "POST") {
      input = route.request().postDataJSON();
      job = { id: 5, source_name: "Web", period_start: 1000000, period_end: 2000000,
        completed: 501, total: 6213, bytes: 21 * 1024 * 1024, status: "running", error: null };
      return route.fulfill({ status: 202, json: job });
    }
    if (pathname === "/api/exports") return route.fulfill({ json: { items: job ? [job] : [], next: null } });
    if (pathname === "/api/exports/5/download" && !downloadAvailable) return route.fulfill({ status: 404 });
    if (pathname === "/api/exports/5/download") return route.fulfill({
      headers: { "content-disposition": 'attachment; filename="traffic-5.jsonl"' }, body: '{}\n',
    });
    if (pathname === "/api/exports/5" && method === "DELETE") {
      job = null;
      return route.fulfill({ status: 204 });
    }
    return route.fulfill({ json: { items: [], next_cursor: null } });
  });

  await page.goto("/");
  const exportsTab = page.getByRole("button", { name: "Exports", exact: true });
  await exportsTab.click();
  const minutes = page.getByLabel("Last N minutes");
  await expect(minutes).toHaveValue("5");
  await page.getByLabel("Source", { exact: true }).selectOption("2");
  await minutes.fill("17");
  const all = page.getByLabel("Entire available period");
  for (const width of [1440, 900, 768, 375, 320]) {
    await page.setViewportSize({ width, height: 900 });
    const numberBox = await minutes.boundingBox();
    const checkbox = await all.boundingBox();
    expect(checkbox.x - (numberBox.x + numberBox.width)).toBeGreaterThanOrEqual(24);
    expect(Math.abs((checkbox.y + checkbox.height / 2) - (numberBox.y + numberBox.height / 2))).toBeLessThan(1);
    const select = await page.getByLabel("Source", { exact: true }).boundingBox();
    const arrow = await page.locator(".export-select svg").boundingBox();
    expect(select.x + select.width - (arrow.x + arrow.width)).toBeCloseTo(12, 0);
  }
  await page.setViewportSize({ width: 1280, height: 800 });
  await all.check();
  await expect(minutes).toBeDisabled();
  await all.uncheck();
  await expect(minutes).toHaveValue("17");
  await all.check();
  await page.getByRole("button", { name: "Create export" }).click();
  await expect(page.getByRole("progressbar")).toHaveAccessibleName("501 of 6,213 sessions written");
  expect(input).toEqual({ source_id: 2, minutes: null });
  await expect(page.getByText("File exceeds 20 MiB")).toBeVisible();
  await expect(page.getByRole("link", { name: "Download" })).toHaveCount(0);

  await page.getByRole("button", { name: "Sources", exact: true }).click();
  await exportsTab.click();
  await expect(page.getByRole("progressbar")).toBeVisible();
  job = { ...job, completed: 6213, status: "ready" };
  const download = page.waitForEvent("download");
  await page.getByRole("link", { name: "Download" }).click();
  expect((await download).suggestedFilename()).toBe("traffic-5.jsonl");
  downloadAvailable = false;
  await page.getByRole("link", { name: "Download" }).click();
  await expect(page.getByRole("alert")).toHaveText("HTTP 404");
  page.once("dialog", dialog => dialog.accept());
  await page.getByRole("button", { name: "Delete", exact: true }).click();
  await expect(page.getByText("No exports yet")).toBeVisible();
  await page.getByRole("button", { name: "Switch to Russian" }).click();
  await page.setViewportSize({ width: 375, height: 812 });
  await expect(page.getByRole("heading", { name: "Выгрузки" })).toBeVisible();
  await expect(page.getByLabel("Весь доступный период")).toBeEnabled();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
});
