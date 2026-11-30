/**
 * PlanPanel (#235): checkout goes through the same-origin `/console-api/`
 * proxy, a trial can be fulfilled immediately, a paid order is polled until
 * fulfilled, and every non-ready Console state keeps the purchase buttons
 * disabled instead of looking purchasable.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';

const h = vi.hoisted(() => ({
  billing: vi.fn(),
  authHeaders: vi.fn(),
}));

vi.mock('react-i18next', () => ({
  useTranslation: () => ({ i18n: { language: 'en-US' } }),
}));

vi.mock('@/hooks/useUser', () => ({
  useUser: () => ({ user: { plan_display_name: 'dsalpha_free' } }),
}));

vi.mock('@/lib/roostBilling', () => ({
  getRoostBilling: h.billing,
}));

vi.mock('@/lib/authToken', () => ({
  authHeaders: h.authHeaders,
}));

import { PlanPanel } from '../PlanPanel';

const READY_BILLING = {
  enabled: true,
  available: true,
  plan: 'dsalpha_free',
  remaining_credits: 1000,
  credit_limit: 1000,
  used_credits: 0,
};

const PENDING_ORDER = {
  id: 'ord_1',
  sku: 'plan_dsalpha_plus_30d',
  status: 'pending',
  amount_cents: 14_900,
  credits: 18_000,
  qr_url: 'https://console.example/qr.png',
};

function response(body: unknown, ok = true, status = 200) {
  return { ok, status, json: async () => body } as Response;
}

function codedError(status: number, code: string, message = code) {
  return Object.assign(new Error(message), {
    response: { status, data: { detail: { code, message } }, headers: {} },
  });
}

function postCalls(fetchMock: ReturnType<typeof vi.fn>) {
  return fetchMock.mock.calls.filter(
    ([, init]) => (init as RequestInit | undefined)?.method === 'POST',
  );
}

describe('PlanPanel', () => {
  const fetchMock = vi.fn();
  const realSetTimeout = window.setTimeout.bind(window);

  beforeEach(() => {
    h.billing.mockReset().mockResolvedValue(READY_BILLING);
    h.authHeaders.mockReset().mockResolvedValue({ Authorization: 'Bearer test-token' });
    fetchMock.mockReset();
    vi.stubGlobal('fetch', fetchMock);
    // Fulfilment schedules a full-page reload; a test must not navigate. Keep
    // every shorter timer (React/testing-library) real.
    vi.spyOn(window, 'setTimeout').mockImplementation(((fn: TimerHandler, delay?: number) => {
      if ((delay ?? 0) >= 900) return 0;
      return realSetTimeout(fn, delay);
    }) as typeof window.setTimeout);
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it('keeps checkout disabled when the deployment has no Console', async () => {
    h.billing.mockRejectedValue(codedError(503, 'console_unconfigured'));

    render(<PlanPanel />);

    expect(await screen.findByText(/not configured on this deployment/)).toBeInTheDocument();
    const buttons = screen.getAllByRole('button', { name: 'Unavailable' });
    expect(buttons.length).toBeGreaterThan(0);
    for (const button of buttons) expect(button).toBeDisabled();
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('keeps checkout disabled when the user is signed out', async () => {
    h.billing.mockRejectedValue(codedError(401, 'unauthorized', 'missing bearer'));

    render(<PlanPanel />);

    expect(await screen.findByText('Sign in before subscribing.')).toBeInTheDocument();
    for (const button of screen.getAllByRole('button', { name: 'Unavailable' })) {
      expect(button).toBeDisabled();
    }
  });

  it('keeps checkout disabled when the user has no Console organization', async () => {
    h.billing.mockRejectedValue(codedError(403, 'no_org', 'no organization'));

    render(<PlanPanel />);

    expect(await screen.findByText(/has no Console organization/)).toBeInTheDocument();
    for (const button of screen.getAllByRole('button', { name: 'Unavailable' })) {
      expect(button).toBeDisabled();
    }
  });

  it('creates the Console order with the selected SKU and the user Bearer', async () => {
    fetchMock.mockImplementation(async (url: string, init?: RequestInit) => {
      expect(url).toBe('/console-api/v1/billing/orders');
      expect(init?.method).toBe('POST');
      expect(new Headers(init?.headers).get('Authorization')).toBe('Bearer test-token');
      expect(JSON.parse(String(init?.body))).toEqual({ sku: 'plan_dsalpha_plus_30d' });
      return response({ order: PENDING_ORDER });
    });

    render(<PlanPanel />);
    fireEvent.click(await screen.findByRole('button', { name: 'Subscribe · ¥149' }));

    expect(await screen.findByText('Scan to pay')).toBeInTheDocument();
    expect(screen.getByAltText('Payment QR code')).toHaveAttribute(
      'src',
      'https://console.example/qr.png',
    );
    expect(postCalls(fetchMock)).toHaveLength(1);
  });

  it('shows the Console refusal when creating an order fails', async () => {
    fetchMock.mockResolvedValue(
      response({ error: { message: 'sku is not available' } }, false, 400),
    );

    render(<PlanPanel />);
    fireEvent.click(await screen.findByRole('button', { name: 'Subscribe · ¥149' }));

    expect(await screen.findByText('sku is not available')).toBeInTheDocument();
  });

  it('treats a trial as fulfilled without polling and refreshes billing', async () => {
    const fulfilled = { ...PENDING_ORDER, sku: 'trial_dsalpha_plus_7d', status: 'fulfilled' };
    fetchMock.mockResolvedValue(response({ order: fulfilled }));

    render(<PlanPanel />);
    fireEvent.click((await screen.findAllByRole('button', { name: 'Try 7 days' }))[0]);

    expect(await screen.findByText('Activated')).toBeInTheDocument();
    await waitFor(() => expect(h.billing).toHaveBeenCalledTimes(2));
    // Only the POST: a fulfilled order never enters the polling effect.
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it('polls the order until Console reports it fulfilled', async () => {
    const fulfilled = { ...PENDING_ORDER, status: 'fulfilled' };
    let polls = 0;
    fetchMock.mockImplementation(async (url: string, init?: RequestInit) => {
      if (init?.method === 'POST') return response({ order: PENDING_ORDER });
      polls += 1;
      expect(url).toBe('/console-api/v1/billing/orders/ord_1');
      return response({ order: fulfilled });
    });

    render(<PlanPanel />);
    fireEvent.click(await screen.findByRole('button', { name: 'Subscribe · ¥149' }));

    expect(await screen.findByText('Activated')).toBeInTheDocument();
    expect(polls).toBe(1);
    await waitFor(() => expect(h.billing).toHaveBeenCalledTimes(2));
  });
});
