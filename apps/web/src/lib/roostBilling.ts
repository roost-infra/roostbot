import { api } from '@/api/client';

export interface RoostBilling {
  enabled: boolean;
  available: boolean;
  plan?: string | null;
  access_tier?: number | null;
  remaining_credits?: number | null;
  credit_limit?: number | null;
  used_credits?: number | null;
  allowed?: boolean | null;
}

/**
 * Normalise the backend's plan/usage payload.
 *
 * The backend returns `null` (not `0`) when Console is unconfigured or
 * unreachable, so the panel can say "unavailable" instead of showing a
 * misleading zero balance. Keep that distinction here.
 */
export function mapRoostBilling(data: Partial<RoostBilling> | null | undefined): RoostBilling {
  return {
    enabled: data?.enabled === true,
    available: data?.available === true,
    plan: data?.plan ?? null,
    access_tier: data?.access_tier ?? null,
    remaining_credits: data?.remaining_credits ?? null,
    credit_limit: data?.credit_limit ?? null,
    used_credits: data?.used_credits ?? null,
    allowed: data?.allowed ?? null,
  };
}

/** The caller's shared Roost wallet, proxied by the backend from Console. */
export async function getRoostBilling(): Promise<RoostBilling> {
  const { data } = await api.get('/api/v1/billing/roost');
  return mapRoostBilling(data as Partial<RoostBilling> | null);
}
