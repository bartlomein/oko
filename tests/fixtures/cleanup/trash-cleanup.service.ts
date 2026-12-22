import { TRASH_CLEANUP_BATCH_SIZE } from './batch.constant';
import { TRASH_CLEANUP_MAX_RECORDS } from './max-records.constant';
import { type TrashStore } from './trash-store';

export type TrashCleanupRequest = {
  accountId: string;
  retentionDays: number;
};

type ExpiredQuery = {
  accountId: string;
  folder: string;
  before: Date;
  quota: number;
};

export class TrashCleanupService {
  private readonly maxRecords = TRASH_CLEANUP_MAX_RECORDS;
  private readonly batchSize = TRASH_CLEANUP_BATCH_SIZE;

  constructor(
    private readonly store: TrashStore,
    private readonly log: (line: string) => void,
  ) {}

  async cleanupAccountTrash(request: TrashCleanupRequest): Promise<number> {
    const { accountId, retentionDays } = request;
    const folders = await this.store.listFolders(accountId);

    if (folders.length === 0) {
      this.log(`Account ${accountId} has no folders`);

      return 0;
    }

    const before = this.cutoff(retentionDays);
    let removedTotal = 0;

    for (const folder of folders) {
      if (removedTotal >= this.maxRecords) {
        this.log(`Account ${accountId} reached the limit of ${this.maxRecords}`);
        break;
      }

      const removed = await this.removeExpired({
        accountId,
        folder,
        before,
        quota: this.maxRecords - removedTotal,
      });

      if (removed > 0) {
        this.log(`Removed ${removed} record(s) from ${folder}`);
      }

      removedTotal += removed;
    }

    this.log(`Removed ${removedTotal} record(s) from account ${accountId}`);

    return removedTotal;
  }

  private async removeExpired(query: ExpiredQuery): Promise<number> {
    const { accountId, folder, before, quota } = query;

    if (quota <= 0) {
      return 0;
    }

    let removed = 0;

    while (removed < quota) {
      const take = Math.min(this.batchSize, quota - removed);

      const expired = await this.store.findExpired({
        accountId,
        folder,
        before,
        oldestFirst: true,
        take,
      });

      if (expired.length === 0) {
        break;
      }

      await this.store.remove(accountId, folder, expired);
      removed += expired.length;
    }

    return removed;
  }

  private cutoff(retentionDays: number): Date {
    const day = 24 * 60 * 60 * 1000;

    return new Date(Date.now() - retentionDays * day);
  }
}
