import type { TFunction } from 'i18next';
import type { TrajectoryKind, TrajectoryStatus } from './project';

export function kindLabel(t: TFunction, kind: TrajectoryKind): string {
  switch (kind) {
    case 'user': return t('chat.trajectory.kinds.user');
    case 'assistant': return t('chat.trajectory.kinds.assistant');
    case 'reasoning': return t('chat.trajectory.kinds.reasoning');
    case 'tool': return t('chat.trajectory.kinds.tool');
    case 'compaction': return t('chat.trajectory.kinds.compaction');
    case 'summary': return t('chat.trajectory.kinds.summary');
    case 'system': return t('chat.trajectory.kinds.system');
    case 'approval': return t('chat.trajectory.kinds.approval');
    case 'error': return t('chat.trajectory.kinds.error');
    case 'plan': return t('chat.trajectory.kinds.plan');
    case 'command': return t('chat.trajectory.kinds.command');
    case 'subagent': return t('chat.trajectory.kinds.subagent');
    case 'artifact': return t('chat.trajectory.kinds.artifact');
    default: return t('chat.trajectory.kinds.other');
  }
}

export function statusLabel(t: TFunction, status: TrajectoryStatus, inProgress: boolean): string {
  if (inProgress) return t('chat.trajectory.running');
  if (status === 'failed') return t('chat.trajectory.failed');
  return t('chat.trajectory.completed');
}
