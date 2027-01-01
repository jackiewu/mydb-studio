import { Component, type ErrorInfo, type ReactNode } from "react";
import { copyText } from "../copy";

interface Props {
  children: ReactNode;
  /** Shown as a button when given, e.g. to leave a page that failed. */
  onBack?: () => void;
  backLabel?: string;
}

interface State {
  error: Error | null;
  stack: string;
}

/**
 * Catches a render error below it and shows it, instead of React unmounting
 * everything and leaving a blank window.
 */
export class ErrorBoundary extends Component<Props, State> {
  state: State = { error: null, stack: "" };

  static getDerivedStateFromError(error: unknown): Partial<State> {
    return { error: error instanceof Error ? error : new Error(String(error)) };
  }

  componentDidCatch(error: unknown, info: ErrorInfo) {
    console.error("Render error", error, info.componentStack);
    this.setState({ stack: info.componentStack ?? "" });
  }

  private reset = () => this.setState({ error: null, stack: "" });

  render() {
    const { error, stack } = this.state;
    if (!error) return this.props.children;
    const details = `${error.name}: ${error.message}\n${error.stack ?? ""}\n\nComponent stack:${stack}`;
    return (
      <div className="error-boundary">
        <h2>這個畫面發生錯誤</h2>
        <p className="muted">畫面沒有顯示出來，但資料和連線不受影響。可以返回、再試一次，或重新載入視窗。</p>
        <pre>{error.message}</pre>
        <div className="actions">
          {this.props.onBack && (
            <button
              onClick={() => {
                this.reset();
                this.props.onBack?.();
              }}
            >
              {this.props.backLabel ?? "← 返回"}
            </button>
          )}
          <button onClick={this.reset}>再試一次</button>
          <button onClick={() => window.location.reload()}>重新載入視窗</button>
          <button onClick={() => copyText(details)}>複製錯誤細節</button>
        </div>
      </div>
    );
  }
}
