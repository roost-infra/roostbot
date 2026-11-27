/**
 * Minimal DOM test environment for a single file that opts in with
 * `// @vitest-environment jsdom`.
 *
 * The repo's vitest setup (`src/test/setup.ts`) is not wired into a config yet,
 * so a DOM test that needs jest-dom matchers or the layout-API shims pulls them
 * in here — this is not a global setup and does not change other files.
 */
import '@testing-library/jest-dom/vitest';

if (typeof window !== 'undefined') {
  // framer-motion and the responsive hooks read matchMedia at module scope.
  if (!window.matchMedia) {
    Object.defineProperty(window, 'matchMedia', {
      configurable: true,
      writable: true,
      value: (query: string) => ({
        matches: false,
        media: query,
        onchange: null,
        addListener: () => {},
        removeListener: () => {},
        addEventListener: () => {},
        removeEventListener: () => {},
        dispatchEvent: () => false,
      }),
    });
  }

  // jsdom has no layout engine.
  class ObserverMock {
    observe() {}
    unobserve() {}
    disconnect() {}
    takeRecords() {
      return [];
    }
  }
  window.ResizeObserver ??= ObserverMock as unknown as typeof ResizeObserver;
  window.IntersectionObserver ??= ObserverMock as unknown as typeof IntersectionObserver;

  // jsdom has no canvas.
  HTMLCanvasElement.prototype.getContext = (() => null) as typeof HTMLCanvasElement.prototype.getContext;
}
