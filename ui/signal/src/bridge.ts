import { parseSnapshot } from './model.ts';

export type NativeCommand = 'primary' | 'stop' | 'tab' | 'screen' | 'mic';

export interface NativeBridge {
  postMessage(message: { version: 1; kind: 'ready' | 'height' | 'command'; height?: number; command?: NativeCommand; tab?: 'records' | 'diagnostics' }): void;
  addEventListener(type: 'message', listener: (event: { data: unknown }) => void): void;
}

declare global {
  interface Window { chrome?: { webview?: NativeBridge } }
}

export const bridge = window.chrome?.webview;

export function sendCommand(command: NativeCommand, extra: { tab?: 'records' | 'diagnostics' } = {}): void {
  bridge?.postMessage({ version: 1, kind: 'command', command, ...extra });
}

export function sendReady(): void {
  bridge?.postMessage({ version: 1, kind: 'ready' });
}

export function sendHeight(height: number): void {
  bridge?.postMessage({ version: 1, kind: 'height', height });
}

export { parseSnapshot };
