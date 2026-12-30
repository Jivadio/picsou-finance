import { ChartLineUp } from '@phosphor-icons/react'
import { SidecarSessionPanel } from '@/components/sync/SidecarSessionPanel'
import { remoteViewport } from '@/components/sync/remote-browser-viewport'
import { xtbApi } from '@/features/sync/api'

interface XtbPanelProps {
  onConnected?: () => void
}

const webview = {
  start: () => xtbApi.startWebview(remoteViewport()),
  getStatus: xtbApi.getWebviewStatus,
  cancel: xtbApi.cancelWebview,
}

/** XTB: the member signs in on XTB's own page, in a remote browser. Nothing is typed in Picsou. */
export function XtbPanel({ onConnected }: XtbPanelProps = {}) {
  return (
    <SidecarSessionPanel
      provider="xtb"
      translationPrefix="sync.xtb"
      fieldIdPrefix="xtb"
      loginIcon={ChartLineUp}
      webview={webview}
      remoteViewPath="/api/xtb/webview/view"
      webviewOnly
      onConnected={onConnected}
    />
  )
}
