import React from 'react';
import ChangesView from './ChangesView';
import ReviewDetail from './ReviewDetail';

interface Props {
  workspaceId: string;
  threadId: string | null;
  reviewId: string | null;
  onOpenReview: (reviewId: string | null) => void;
}

/**
 * The Code review tab has two surfaces: the workspace's multi-repo changes
 * (default, no review needed) and one existing review's committed diff.
 */
export default function ReviewPanel({ workspaceId, threadId, reviewId, onOpenReview }: Props): React.ReactElement {
  if (reviewId) {
    return <ReviewDetail workspaceId={workspaceId} reviewId={reviewId} onBack={() => onOpenReview(null)} />;
  }
  return <ChangesView workspaceId={workspaceId} threadId={threadId} onOpenReview={onOpenReview} />;
}
