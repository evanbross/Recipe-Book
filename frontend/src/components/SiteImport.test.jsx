/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
// ai: claude-sonnet-5-6 | 2026-12-28
import { screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { getSiteImports, resumeSiteImport, startSiteImport, stopSiteImport } from '../api/client'
import { renderWithProviders } from '../test/render'
import SiteImport from './SiteImport'
import SiteImportBar from './SiteImportBar'

vi.mock('../api/client')
vi.mock('react-hot-toast', () => ({ default: Object.assign(vi.fn(), { error: vi.fn(), success: vi.fn() }) }))

const site = (extra = {}) => ({
  id: 4, url: 'https://blog.example/', message: 'Stopped. Resume to carry on.', running: null,
  pending: 40, added: 12, duplicate: 1, skipped: 3, failed: 0, ...extra,
})

beforeEach(() => {
  vi.resetAllMocks()
  getSiteImports.mockResolvedValue([])
  startSiteImport.mockResolvedValue({ id: 4 })
  resumeSiteImport.mockResolvedValue({ id: 4 })
  stopSiteImport.mockResolvedValue({})
})

describe('SiteImport', () => {
  it('starts an import with 50 recipes per run', async () => {
    const user = userEvent.setup()
    renderWithProviders(<SiteImport />)

    await user.type(screen.getByLabelText('Site or section address'), 'https://blog.example/')
    await user.click(screen.getByRole('button', { name: 'Start import' }))

    await waitFor(() => expect(startSiteImport.mock.calls).toEqual([[{ url: 'https://blog.example/', limit: 50 }]]))
  })

  it('shows what is left of an earlier import and resumes it with the chosen cap', async () => {
    getSiteImports.mockResolvedValue([site()])
    const user = userEvent.setup()
    renderWithProviders(<SiteImport />)

    expect(await screen.findByText(/12 sent to review · 40 still to check/)).toBeInTheDocument()
    await user.clear(screen.getByLabelText('Recipes per run'))
    await user.type(screen.getByLabelText('Recipes per run'), '20')
    await user.click(screen.getByRole('button', { name: 'Resume' }))

    await waitFor(() => expect(resumeSiteImport.mock.calls).toEqual([[4, { limit: 20 }]]))
  })

  it('says so when the backend has no site import', async () => {
    getSiteImports.mockRejectedValue({ response: { status: 404 } })
    renderWithProviders(<SiteImport />)

    expect(await screen.findByText('Importing a site needs the Rust backend.')).toBeInTheDocument()
  })
})

describe('SiteImportBar', () => {
  it('shows the progress of the running import and stops it', async () => {
    getSiteImports.mockResolvedValue([site({ running: { added: 12, checked: 30, limit: 50, stopping: false } })])
    const user = userEvent.setup()
    renderWithProviders(<SiteImportBar />)

    const progress = await screen.findByRole('progressbar', { name: 'Recipes imported this run' })
    expect(progress).toHaveAttribute('value', '12')
    expect(progress).toHaveAttribute('max', '50')
    expect(screen.getByText(/30 pages checked · 40 still to check/)).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: 'Stop' }))

    await waitFor(() => expect(stopSiteImport.mock.calls).toEqual([[4]]))
  })

  it('is not there when nothing is running', async () => {
    getSiteImports.mockResolvedValue([site()])
    renderWithProviders(<SiteImportBar />)

    await waitFor(() => expect(getSiteImports).toHaveBeenCalled())
    expect(screen.queryByRole('progressbar')).not.toBeInTheDocument()
  })
})
