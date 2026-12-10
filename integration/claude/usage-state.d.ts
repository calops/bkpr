export type UsageCheckpoint = {
  launch: string;
  sequence: number;
  fingerprint?: string;
  observedAt?: number;
};

declare module 'claude-code' {
  interface PluginState {
    'bkpr-native-usage': { checkpoint: UsageCheckpoint };
  }
}
