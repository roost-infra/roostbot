/**
 * The FilePanel "Computer" tab: the machine's desktop, not its browser.
 *
 * Shown only when `desktop_state` is off, starting, or ready. A workspace with
 * no computer, or a computer whose snapshot has no desktop, does not get the tab.
 */
import { Monitor } from 'lucide-react';
import { useTranslation } from 'react-i18next';

import { Button } from '@/components/ui/button';
import type { Computer } from '@/types/api';
import { DesktopPreview } from '@/pages/Computers/DesktopPreview';
import { useDesktopSession } from '@/pages/Computers/useDesktopSession';

import { useComputerActions } from '../../hooks/useComputerActions';

export type ComputerTabPhase = 'off' | 'starting' | 'ready';

/** `null` means the tab should not be offered. */
export function computerTabPhase(
  computer: { desktop_state?: string | null } | null | undefined,
): ComputerTabPhase | null {
  const state = computer?.desktop_state;
  if (state === 'off' || state === 'starting' || state === 'ready') return state;
  return null;
}

export function ComputerTab({ computer }: { computer: Computer }) {
  const { t } = useTranslation();
  const phase = computerTabPhase(computer);
  const { power } = useComputerActions();
  const session = useDesktopSession(computer.computer_id);
  const running = computer.status === 'running';
  const booting = computer.status === 'starting' || computer.status === 'creating' || phase === 'starting';
  const connected = session.state.status === 'connected'
    || session.state.status === 'connecting'
    || session.state.status === 'reconnecting';

  if (booting) {
    return (
      <div className="file-panel-computer" role="status">
        <Monitor className="h-8 w-8" aria-hidden="true" />
        <p>{t('filePanel.computer.starting')}</p>
      </div>
    );
  }

  if (phase === 'off' && !running) {
    return (
      <div className="file-panel-computer">
        <Monitor className="h-8 w-8" aria-hidden="true" />
        <p>{t('computer.cloud.wakeFirst')}</p>
        <Button
          type="button"
          onClick={() => power.mutate({ computerId: computer.computer_id, action: 'start' })}
          disabled={power.isPending}
        >
          {t('computer.cloud.wake')}
        </Button>
      </div>
    );
  }

  if (phase === 'off' && running && computer.desktop_transport) {
    return (
      <div className="file-panel-computer">
        <Monitor className="h-8 w-8" aria-hidden="true" />
        <p>{t('filePanel.computer.desktopOff')}</p>
        <Button type="button" onClick={() => void session.connect('control')}>
          {t('filePanel.computer.startDesktop')}
        </Button>
        {session.state.status === 'error' && (
          <p role="alert" className="text-sm text-destructive">{session.state.message}</p>
        )}
      </div>
    );
  }

  if (phase !== 'ready' || !computer.desktop_transport) {
    return (
      <div className="file-panel-computer">
        <p>{t('computer.cloud.noDesktop')}</p>
      </div>
    );
  }

  return (
    <div className="file-panel-computer is-ready">
      <div className="file-panel-computer-stage">
        {connected ? (
          <>
            <img ref={session.picture} className="absolute inset-0 h-full w-full object-contain" alt={t('computer.cloud.previewAlt', { name: computer.name })} />
            <div
              ref={session.vnc}
              tabIndex={0}
              aria-label={t('computer.cloud.inputSurface')}
              className="absolute inset-0 outline-none"
            />
          </>
        ) : (
          <DesktopPreview computer={computer} />
        )}
      </div>
      {session.state.status === 'error' && (
        <p role="alert" className="text-sm text-destructive">{session.state.message}</p>
      )}
      <div className="flex justify-center">
        {session.state.status === 'busy' ? (
          <Button type="button" onClick={() => void session.connect('control', true)}>
            {t('computer.cloud.takeover')}
          </Button>
        ) : connected ? (
          <Button type="button" variant="outline" onClick={session.disconnect}>
            {t('computer.cloud.disconnect')}
          </Button>
        ) : (
          <Button type="button" onClick={() => void session.connect('control')}>
            {t('computer.cloud.control')}
          </Button>
        )}
      </div>
    </div>
  );
}
