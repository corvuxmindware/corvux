/**
 * Only `lib/media-request.ts` may switch a microphone or camera on: it is what
 * switches it off again when the screen was closed while waiting. How that
 * behaves is tested in `recorder-close.test.tsx` and `qr-scanner.test.tsx`.
 */
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { expect, it } from "vitest";

it("every microphone and camera request goes through createMediaRequest", () => {
  const src = join(process.cwd(), "src");
  const callers = readdirSync(src, { recursive: true, encoding: "utf8" })
    .map((file) => file.replaceAll("\\", "/"))
    .filter((file) => /\.tsx?$/.test(file))
    .filter((file) =>
      /mediaDevices\??\.(getUserMedia|getDisplayMedia)\s*\(/.test(
        readFileSync(join(src, file), "utf8"),
      ),
    );
  expect(callers).toEqual(["lib/media-request.ts"]);
});
