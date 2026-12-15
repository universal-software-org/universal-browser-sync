import type { HistoryApi } from '@/collections/history';

/** In-memory `browser.history`. Like Chrome, it can be told to ignore visitTime. */
export class FakeHistory implements HistoryApi {
  readonly visits = new Map<string, number[]>();
  readonly titles = new Map<string, string>();
  /** Like the browser, writes fire history events (wired to the tracker). */
  events = {
    onVisited: async (_item: { url: string; title?: string }) => undefined as unknown,
    onVisitRemoved: async (_removal: { allHistory: boolean; urls: string[] }) => undefined as unknown,
  };

  constructor(
    private readonly canSetVisitTime: boolean,
    private readonly clock: () => number,
  ) {}

  /** A real visit by the user. */
  visit(url: string, time: number, title = url): void {
    this.visits.set(url, [...(this.visits.get(url) ?? []), time]);
    this.titles.set(url, title);
  }

  /** Like the browser, most recently visited first. */
  async search(_query: { text: string; startTime: number; maxResults: number }) {
    return [...this.visits]
      .map(([url, times]) => ({ url, title: this.titles.get(url), lastVisitTime: Math.max(...times) }))
      .sort((a, b) => b.lastVisitTime - a.lastVisitTime);
  }

  async getVisits({ url }: { url: string }) {
    return (this.visits.get(url) ?? []).map((visitTime) => ({ visitTime }));
  }

  async addUrl({ url, title, visitTime }: { url: string; title?: string; visitTime?: number }) {
    const time = this.canSetVisitTime && visitTime !== undefined ? visitTime : this.clock();
    this.visit(url, time, title ?? this.titles.get(url) ?? url);
    await this.events.onVisited({ url, title });
  }

  async deleteUrl({ url }: { url: string }) {
    this.visits.delete(url);
    await this.events.onVisitRemoved({ allHistory: false, urls: [url] });
  }
}
