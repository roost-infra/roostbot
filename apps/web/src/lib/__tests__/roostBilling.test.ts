// @vitest-environment node
import { describe, it, expect, vi, beforeEach } from 'vitest';
import type { Mock } from 'vitest';

vi.mock('@/api/client', () => ({
  api: {
    get: vi.fn(),
  },
}));

import { api } from '@/api/client';
import { getRoostBilling, mapRoostBilling } from '../roostBilling';

const mockGet = api.get as Mock;

describe('roostBilling field mapping', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it('maps Console validate fields straight into the PlanPanel shape', async () => {
    mockGet.mockResolvedValue({
      data: {
        enabled: true,
        available: true,
        plan: 'Pro',
        access_tier: 2,
        remaining_credits: 1234,
        credit_limit: 38000,
        used_credits: 36766,
        allowed: true,
      },
    });

    await expect(getRoostBilling()).resolves.toEqual({
      enabled: true,
      available: true,
      plan: 'Pro',
      access_tier: 2,
      remaining_credits: 1234,
      credit_limit: 38000,
      used_credits: 36766,
      allowed: true,
    });
    expect(mockGet).toHaveBeenCalledWith('/api/v1/billing/roost');
  });

  it('keeps an unconfigured Console disabled without inventing a zero balance', () => {
    expect(mapRoostBilling({ enabled: false, available: false })).toEqual({
      enabled: false,
      available: false,
      plan: null,
      access_tier: null,
      remaining_credits: null,
      credit_limit: null,
      used_credits: null,
      allowed: null,
    });
  });

  it('keeps a configured but unreachable Console available:false', () => {
    const billing = mapRoostBilling({ enabled: true, available: false });
    expect(billing.enabled).toBe(true);
    expect(billing.available).toBe(false);
    expect(billing.remaining_credits).toBeNull();
  });
});
