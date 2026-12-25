// @vitest-environment happy-dom
/**
 * A pop-up with a text field must stay above the on-screen keyboard.
 *
 * On iPhone and newer Android the keyboard covers the bottom of the page and
 * `--corvux-keyboard-inset` says by how much. A full-screen layer that ignores
 * it leaves its buttons behind the keyboard, as the New note sheet did.
 */
import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { render } from "solid-js/web";
import { afterEach, describe, expect, it } from "vitest";
import BottomSheet from "../../src/components/BottomSheet/BottomSheet";

const COMPONENTS = join(__dirname, "../../src/components");
const LIFT = "var(--corvux-keyboard-inset";
/** Its full-screen layer only shows a QR code; its fields are in Settings. */
const NO_FIELD_IN_LAYER = ["Settings/SyncSection/IrohPairingPanel.tsx"];

let dispose: (() => void) | undefined;
afterEach(() => dispose?.());

const openSheet = (placement?: "bottom" | "center") => {
  dispose = render(
    () => (
      <BottomSheet title="New note" placement={placement} onClose={() => {}}>
        <input />
      </BottomSheet>
    ),
    document.body,
  );
  const dialog = document.querySelector<HTMLElement>('[role="dialog"]')!;
  return { dialog, layer: dialog.parentElement! };
};

describe("pop-ups and the on-screen keyboard", () => {
  it.each(["bottom", "center"] as const)(
    "lifts a %s sheet above the keyboard and keeps it on screen",
    (placement) => {
      const { dialog, layer } = openSheet(placement);
      expect(layer.style.paddingBottom).toContain(LIFT);
      // A share of the whole screen can be taller than the room that is left.
      expect(dialog.className).toMatch(/max-h-\[min\(\d+vh,100%\)\]/);
    },
  );

  /** Components with a full-screen layer and a text field, that fail `ok`. */
  const popupsFailing = (ok: (src: string) => boolean) =>
    readdirSync(COMPONENTS, { recursive: true, encoding: "utf8" })
      .filter((file) => file.endsWith(".tsx"))
      .map((file) => file.replaceAll("\\", "/"))
      .filter((file) => !NO_FIELD_IN_LAYER.includes(file))
      .filter((file) => {
        const src = readFileSync(join(COMPONENTS, file), "utf8");
        const popup =
          src.includes("fixed inset-0") && /<(input|textarea)\b/.test(src);
        return popup && !ok(src);
      });

  it("every full-screen layer with a text field makes room for the keyboard", () => {
    expect(popupsFailing((src) => src.includes(LIFT))).toEqual([]);
  });

  it("every one of them shrinks or scrolls when little room is left", () => {
    const fits =
      /max-h-full|max-h-\[min\(\d+vh,100%\)\]|fixed inset-0[^"`]*overflow-y-auto/;
    expect(popupsFailing((src) => fits.test(src))).toEqual([]);
  });

  it.each([
    "CommandPalette/CommandPalette.tsx",
    "QuickSwitcher/QuickSwitcher.tsx",
    "PathFinder/PathFinderModal.tsx",
  ])("%s shrinks its list, not its search field", (file) => {
    const src = readFileSync(join(COMPONENTS, file), "utf8");
    // Without the column layout the list keeps its height and is cut off.
    expect(src).toMatch(/max-h-full flex flex-col/);
  });

  it("the welcome screen can be scrolled to its top", () => {
    const src = readFileSync(
      join(COMPONENTS, "Onboarding/Onboarding.tsx"),
      "utf8",
    );
    // `items-center` puts the top of tall content out of reach of the scroll.
    const layer = src.match(/class="(fixed inset-0[^"]*overflow-y-auto[^"]*)"/);
    expect(layer?.[1]).not.toMatch(/items-center/);
    expect(src).toMatch(/class="[^"]*\bm-auto\b/);
  });
});
