import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import App from "./App";
import Overlay, { OverlayFailed } from "./Overlay";
import "@fontsource-variable/inter";
import "./styles.css";
import { applyTheme, ErrorBoundary, initialTheme, IS_MAC } from "./ui";

const isOverlay = location.hash === "#overlay";
if (isOverlay) document.documentElement.classList.add("overlay-window");
else if (IS_MAC && "__TAURI_INTERNALS__" in window) document.documentElement.classList.add("mac-window");
applyTheme(initialTheme());

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    {isOverlay ? <ErrorBoundary fallback={(_, reset) => <OverlayFailed reset={reset} />}><Overlay /></ErrorBoundary> : <App />}
  </StrictMode>,
);
