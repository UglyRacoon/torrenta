import { expect, test } from "@playwright/test";
import { openApp } from "./helpers";

test("автовыключение показывает ожидающую загрузку и отменяется", async ({ page }) => {
  await openApp(page);
  const toggle = page.locator(".autoshut");
  const strip = page.locator(".autoshut__strip");

  await expect(toggle).toHaveAttribute("aria-checked", "false");
  await expect(strip).toBeHidden();

  await toggle.click();
  await expect(toggle).toHaveAttribute("aria-checked", "true");
  // В демо-списке есть незавершённые загрузки: вместо молчаливого ожидания
  // показываем, какой именно торрент и почему мешает выключению.
  await expect(strip).toBeVisible();
  await expect(strip).toContainText("Ожидание:");
  await expect(strip).toContainText(/загрузка|очеред|паузе|проверка|метаданн/i);
  // Событие автовыключения несёт полное состояние: после него переключатель
  // обязан остаться включённым.
  await expect(toggle).toHaveAttribute("aria-checked", "true");

  await page.locator(".autoshut__cancel").click();
  await expect(toggle).toHaveAttribute("aria-checked", "false");
  await expect(strip).toBeHidden();
});
