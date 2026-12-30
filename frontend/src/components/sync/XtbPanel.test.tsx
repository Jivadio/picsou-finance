import '@testing-library/jest-dom/vitest'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { fireEvent, render, screen, waitFor } from '@testing-library/react'
import { beforeEach, describe, expect, it, vi } from 'vitest'

const { apiGet, apiPost } = vi.hoisted(() => ({ apiGet: vi.fn(), apiPost: vi.fn() }))

vi.mock('@/lib/api-client', () => ({
  api: { get: apiGet, post: apiPost, delete: vi.fn() },
}))

vi.mock('react-i18next', () => ({
  useTranslation: () => ({ t: (key: string) => key }),
}))

const { view } = vi.hoisted(() => ({ view: vi.fn() }))
vi.mock('@novnc/novnc', () => ({
  default: class {
    constructor(_target: unknown, url: string) {
      view(url)
    }
    sendKey = vi.fn()
    disconnect = vi.fn()
    addEventListener = vi.fn()
  },
}))

const { XtbPanel } = await import('./XtbPanel')

const DISCONNECTED = {
  isActive: false,
  syncStatus: 'IDLE',
  lastSyncStartedAt: null,
  lastSyncCompletedAt: null,
  lastSyncError: null,
}

function renderPanel() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <XtbPanel />
    </QueryClientProvider>,
  )
}

describe('XtbPanel', () => {
  beforeEach(() => {
    vi.clearAllMocks()
  })

  it('opens the remote browser on XTB and asks for no credentials', async () => {
    apiGet.mockResolvedValue({ data: { ...DISCONNECTED, webviewLoginSupported: true } })
    apiPost.mockResolvedValue({
      data: { processId: 'p-1', status: 'WAITING_LOGIN', remoteView: true },
    })
    renderPanel()

    fireEvent.click(await screen.findByRole('button', { name: 'sync.xtb.webview.connect' }))

    await waitFor(() =>
      expect(apiPost).toHaveBeenCalledWith('/xtb/webview/start', {
        viewport: expect.objectContaining({ width: expect.any(Number) }),
      }),
    )
    await waitFor(() =>
      expect(view).toHaveBeenCalledWith(expect.stringContaining('/api/xtb/webview/view/p-1')),
    )
    expect(document.querySelector('input[type="password"]')).toBeNull()
  })

  it('shows no login form where the remote browser is missing', async () => {
    apiGet.mockResolvedValue({ data: DISCONNECTED })
    renderPanel()

    expect(await screen.findByText('sync.xtb.scope')).toBeInTheDocument()
    expect(document.querySelector('form')).toBeNull()
    expect(screen.queryByRole('button', { name: 'sync.xtb.webview.connect' })).toBeNull()
  })
})
