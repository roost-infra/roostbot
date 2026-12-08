/**
 * The shared big-order threshold. The dock owns the amount, so the tape and
 * the price-level flow read the same filtered trades; this input is rendered
 * on both tabs so the filter is adjustable wherever it applies.
 */
import { useTranslation } from 'react-i18next';

export interface FlowThresholdInputProps {
  minAmount: number;
  onMinAmountChange: (value: number) => void;
}

export function FlowThresholdInput({ minAmount, onMinAmountChange }: FlowThresholdInputProps) {
  const { t } = useTranslation();
  return (
    <label className="flow-threshold">
      <span>{t('marketView.flow.bigOrder')}</span>
      <input
        type="number"
        min={0}
        step={1000}
        inputMode="numeric"
        value={minAmount > 0 ? minAmount : ''}
        placeholder={t('marketView.flow.allOrders')}
        onChange={(event) => {
          const next = Number(event.target.value);
          onMinAmountChange(Number.isFinite(next) && next > 0 ? next : 0);
        }}
        aria-label={t('marketView.flow.bigOrderHint')}
      />
    </label>
  );
}
