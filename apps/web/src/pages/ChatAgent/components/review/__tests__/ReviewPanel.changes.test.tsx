/**
 * Code review opens on the workspace's uncommitted changes: repositories are
 * discovered first, each repo's status and worktree diff stay separate, and
 * Create review is a second step that must name a repo.
 */
import React from 'react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { fireEvent, screen, waitFor } from '@testing-library/react';
import { renderWithProviders } from '@/test/utils';
import type { GitStatus, ReviewView, WorkspaceRepo, WorktreeDiff } from '@/pages/ChatAgent/utils/api/reviews';

const api = vi.hoisted(() => ({
  listWorkspaceRepos: vi.fn(),
  getWorkspaceGitStatus: vi.fn(),
  getWorkspaceGitDiff: vi.fn(),
  listReviews: vi.fn(),
  createReview: vi.fn(),
  getReview: vi.fn(),
  getReviewDiff: vi.fn(),
  listReviewComments: vi.fn(),
  createReviewComment: vi.fn(),
  updateReviewComment: vi.fn(),
  sendReview: vi.fn(),
}));

vi.mock('@/pages/ChatAgent/utils/api/reviews', () => api);

import ReviewPanel from '../ReviewPanel';

const REPO_A: WorkspaceRepo = {
  path: 'repo-a', name: 'repo-a', branch: 'main', head_sha: 'a'.repeat(40), dirty: true, changed_files: 1,
};
const REPO_B: WorkspaceRepo = {
  path: 'repo-b', name: 'repo-b', branch: 'dev', head_sha: 'b'.repeat(40), dirty: false, changed_files: 1,
};

const STATUS_A: GitStatus = {
  repo_path: 'repo-a', branch: 'main', head_sha: 'a'.repeat(40), dirty: true,
  files: [{ path: 'src/a.ts', status: 'modified', additions: 1, deletions: 0, binary: false }],
};
const STATUS_B: GitStatus = {
  repo_path: 'repo-b', branch: 'dev', head_sha: 'b'.repeat(40), dirty: false,
  files: [{ path: 'lib/b.ts', status: 'modified', additions: 1, deletions: 0, binary: false }],
};

const DIFF_A: WorktreeDiff = {
  repo_path: 'repo-a', path: 'src/a.ts', status: 'modified', binary: false,
  patch: '@@ -1 +1,2 @@\n import x\n+const a = 1',
};
const DIFF_B: WorktreeDiff = {
  repo_path: 'repo-b', path: 'lib/b.ts', status: 'modified', binary: false,
  patch: '@@ -1 +1,2 @@\n import y\n+const b = 2',
};

const REVIEW: ReviewView = {
  id: 'r1', workspace_id: 'ws', thread_id: 'th', bot_id: null, repo_path: 'repo-a',
  base_ref: 'origin/main', base_sha: 'a'.repeat(40), head_sha: 'b'.repeat(40), status: 'open',
  created_by: 'u', created_at: '2026-01-01T00:00:00.000Z', sent_at: null, closed_at: null,
  comment_count: 0, unread: 0,
};

function renderPanel(props: Partial<React.ComponentProps<typeof ReviewPanel>> = {}) {
  const onOpenReview = vi.fn();
  const view = renderWithProviders(
    <ReviewPanel workspaceId="ws" threadId="th" reviewId={null} onOpenReview={onOpenReview} {...props} />,
  );
  return { ...view, onOpenReview };
}

beforeEach(() => {
  vi.clearAllMocks();
  api.listWorkspaceRepos.mockResolvedValue([REPO_A, REPO_B]);
  api.getWorkspaceGitStatus.mockImplementation((_workspaceId: string, repo: string) =>
    Promise.resolve(repo === 'repo-a' ? STATUS_A : STATUS_B));
  api.getWorkspaceGitDiff.mockImplementation((_workspaceId: string, repo: string) =>
    Promise.resolve(repo === 'repo-a' ? DIFF_A : DIFF_B));
  api.listReviews.mockResolvedValue([]);
  api.createReview.mockResolvedValue(REVIEW);
  api.getReview.mockResolvedValue(REVIEW);
  api.getReviewDiff.mockResolvedValue({
    review_id: 'r1', base_sha: REPO_A.head_sha!, head_sha: REPO_B.head_sha!,
    files: [{
      path: 'src/a.ts', old_path: null, status: 'modified', old_blob_sha: null, new_blob_sha: null,
      additions: 1, deletions: 0, binary: false, patch: '@@ -1 +1,2 @@\n import x\n+const a = 1', truncated: false,
    }],
    truncated: false,
  });
  api.listReviewComments.mockResolvedValue([]);
});

describe('ReviewPanel changes view', () => {
  it('discovers every repo and keeps each repo’s changes separate', async () => {
    renderPanel();

    expect(await screen.findByRole('button', { name: /repo-a/ })).toBeTruthy();
    expect(screen.getByRole('button', { name: /repo-b/ })).toBeTruthy();
    await waitFor(() => expect(api.getWorkspaceGitStatus).toHaveBeenCalledWith('ws', 'repo-a'));
    expect(await screen.findByRole('button', { name: /src\/a\.ts/ })).toBeTruthy();
    expect(await screen.findByText(/const a = 1/)).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: /repo-b/ }));
    await waitFor(() => expect(api.getWorkspaceGitStatus).toHaveBeenCalledWith('ws', 'repo-b'));
    expect(await screen.findByRole('button', { name: /lib\/b\.ts/ })).toBeTruthy();
    expect(screen.queryByText('src/a.ts')).toBeNull();
    await waitFor(() => expect(api.getWorkspaceGitDiff).toHaveBeenCalledWith('ws', 'repo-b', 'lib/b.ts'));
    expect(await screen.findByText(/const b = 2/)).toBeTruthy();
  });

  it('opens on Changes and shows a worktree diff without asking for a base ref', async () => {
    renderPanel();

    expect(await screen.findByText('Repositories')).toBeTruthy();
    expect(screen.getByText('Changes')).toBeTruthy();
    expect(screen.queryByLabelText('Base ref')).toBeNull();
    expect(await screen.findByText(/const a = 1/)).toBeTruthy();
    expect(api.getWorkspaceGitDiff).toHaveBeenCalledWith('ws', 'repo-a', 'src/a.ts');
  });

  it('shows an empty state when the workspace holds no git repository', async () => {
    api.listWorkspaceRepos.mockResolvedValue([]);
    renderPanel();

    expect(await screen.findByText('工作区里没有 git 仓库。')).toBeTruthy();
    expect(api.getWorkspaceGitStatus).not.toHaveBeenCalled();
  });

  it('keeps a dirty repo’s diff readable and only the review range needs committing', async () => {
    renderPanel();

    expect((await screen.findAllByText('dirty')).length).toBeGreaterThan(0);
    expect(await screen.findByText(/const a = 1/)).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: 'Create review' }));
    expect(await screen.findByText(/Changes 仍可查看/)).toBeTruthy();
  });

  it('creates a review from the second step with an explicit repo_path', async () => {
    const { onOpenReview } = renderPanel();
    await screen.findByRole('button', { name: /src\/a\.ts/ });

    fireEvent.click(screen.getByRole('button', { name: 'Create review' }));
    const repository = await screen.findByLabelText('Repository');
    expect(repository).toHaveValue('repo-a');
    fireEvent.change(repository, { target: { value: 'repo-b' } });
    fireEvent.change(screen.getByLabelText('Base ref'), { target: { value: 'origin/main' } });
    fireEvent.click(screen.getByRole('button', { name: 'Create' }));

    await waitFor(() => expect(api.createReview).toHaveBeenCalledWith('ws', {
      thread_id: 'th',
      repo_path: 'repo-b',
      base_ref: 'origin/main',
      head_sha: undefined,
    }));
    expect(onOpenReview).toHaveBeenCalledWith('r1');
  });

  it('opens an existing review with its comments and send action, and goes back to Changes', async () => {
    api.listReviewComments.mockResolvedValue([{
      id: 'c1', review_id: 'r1', path: 'src/a.ts', side: 'new', line: 2, blob_sha: null,
      body: 'looks good', author: 'u', resolved_at: null, created_at: '2026-01-01T00:00:00.000Z',
      updated_at: '2026-01-01T00:00:00.000Z', unread: false, messages: [],
    }]);
    const { onOpenReview } = renderPanel({ reviewId: 'r1' });

    expect(await screen.findByText('looks good')).toBeTruthy();
    expect(screen.getByRole('button', { name: /发送 review/ })).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: '← Changes' }));
    expect(onOpenReview).toHaveBeenCalledWith(null);
  });
});
