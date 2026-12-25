export interface MediaRequest {
  /** Ask for a microphone or camera. `null`: cancelled, or replaced by a newer
   *  request, while waiting. Whatever arrived late is already switched off. */
  open(constraints: MediaStreamConstraints): Promise<MediaStream | null>;
  /** Give up on a request that is still waiting. */
  cancel(): void;
}

/**
 * The one place that switches a microphone or camera on.
 *
 * The phone can take seconds (first a permission question, then the hardware),
 * and the user may close the screen meanwhile. The browser cannot take a
 * request back, so a bare `getUserMedia` then left the microphone recording
 * with nothing on screen (review, 2026-12-22). The caller owns the stream it
 * gets and stops it. `tests/unit/media-request.test.ts` guards this rule.
 */
export function createMediaRequest(): MediaRequest {
  let latest = 0;
  return {
    async open(constraints) {
      const mine = ++latest;
      try {
        const stream = await navigator.mediaDevices.getUserMedia(constraints);
        if (mine === latest) return stream;
        for (const track of stream.getTracks()) track.stop();
      } catch (e) {
        if (mine === latest) throw e;
      }
      return null;
    },
    cancel() {
      latest++;
    },
  };
}
