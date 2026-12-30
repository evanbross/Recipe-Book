/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
// ai: claude-opus-5-5 | 2026-11-14
import { act, screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import {
  getEmailAuthStatus, getEmailScanReport, getEmailScanStatus, getEmailSettings, startEmailScan, updateEmailSettings,
} from '../api/client'
import { renderWithProviders } from '../test/render'
import EmailScanTab from './EmailScanTab'

vi.mock('../api/client')
vi.mock('react-hot-toast', () => ({ default: { error: vi.fn(), success: vi.fn() } }))

const IDLE = { running: false, processed: 0, total: 0, imported: 0, no_recipe: 0, errors: [] }

function runningSince(msAgo) {
  return {
    ...IDLE, running: true, processed: 3, total: 10,
    started_at: new Date(Date.now() - msAgo).toISOString(),
  }
}

describe('EmailScanTab', () => {
  beforeEach(() => {
    getEmailAuthStatus.mockResolvedValue({ authenticated: true })
    getEmailSettings.mockResolvedValue({ auto_import: true, labels: ['Cooking'], scan_inbox: false })
  })

  afterEach(() => {
    vi.useRealTimers()
  })

  it('opens the progress dialog on load when a scan is already running', async () => {
    getEmailScanStatus.mockResolvedValue(runningSince(5_000))

    renderWithProviders(<EmailScanTab />)

    expect(await screen.findByRole('heading', { name: 'Scanning Gmail…' })).toBeInTheDocument()
  })

  // ai: claude-sonnet-5-6 | 2026-12-29
  it('leads to the screen for allowing or blocking senders', async () => {
    renderWithProviders(<EmailScanTab />)

    expect(await screen.findByRole('link', { name: 'Allow or block senders' })).toHaveAttribute('href', '/senders')
  })

  // ai: claude-sonnet-5-6 | 2026-12-29
  it('offers no Gmail connection to a household it does not belong to', async () => {
    getEmailAuthStatus.mockResolvedValue({ authenticated: false, available: false })
    renderWithProviders(<EmailScanTab />)

    expect(await screen.findByText('Gmail on this server belongs to another household.')).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Connect Gmail' })).not.toBeInTheDocument()
  })

  it('stays closed when idle, and opens when a scan is started', async () => {
    getEmailScanStatus.mockResolvedValue(IDLE)
    startEmailScan.mockImplementation(() => {
      getEmailScanStatus.mockResolvedValue(runningSince(0))
      return Promise.resolve({ started: true })
    })
    const user = userEvent.setup()
    renderWithProviders(<EmailScanTab />)

    const scanButton = await screen.findByRole('button', { name: /Scan Now/ })
    expect(screen.queryByRole('heading', { name: 'Scanning Gmail…' })).not.toBeInTheDocument()

    await user.click(scanButton)

    expect(await screen.findByRole('heading', { name: 'Scanning Gmail…' })).toBeInTheDocument()
  })

  // ai: claude-sonnet-5-5 | 2026-12-19
  it('lets a sender be always or never scanned from the scan report, and shows the rule it has', async () => {
    getEmailSettings.mockResolvedValue({
      auto_import: true, labels: ['Cooking'], scan_inbox: false,
      sender_rules: [{ pattern: 'promo.example.com', mode: 'never' }],
    })
    getEmailScanStatus.mockResolvedValue({ ...IDLE, total: 2, processed: 2 })
    startEmailScan.mockResolvedValue({ status: 'started' })
    updateEmailSettings.mockResolvedValue({})
    getEmailScanReport.mockResolvedValue({
      completed_at: '2026-12-19T12:00:00Z', total_processed: 2, imported: 0, no_recipe: 2, error_count: 0, already_scanned: 0,
      entries: [
        { result: 'no_recipe', sender: 'Serious Eats <hi@mail.seriouseats.com>', subject: 'Pasta', folder: 'Cooking', title: null, reason: 'x' },
        { result: 'no_recipe', sender: 'Deals <deals@promo.example.com>', subject: 'Sale', folder: 'Cooking', title: null, reason: 'x' },
        { result: 'error', sender: '(unknown)', subject: '(message ID: 9)', folder: 'Cooking', title: null, reason: 'x' },
      ],
    })
    const user = userEvent.setup()
    renderWithProviders(<EmailScanTab />)

    await user.click(await screen.findByRole('button', { name: /Scan Now/ }))
    await user.click(await screen.findByRole('button', { name: /View Report/ }))

    expect(await screen.findByText('Never scan')).toBeInTheDocument()
    const select = await screen.findByLabelText('Sender rule for Serious Eats <hi@mail.seriouseats.com>')
    expect(screen.queryByLabelText('Sender rule for (unknown)')).not.toBeInTheDocument()
    expect(screen.getByRole('option', { name: 'Always scan everything from mail.seriouseats.com' })).toBeInTheDocument()
    await user.selectOptions(select, 'always|mail.seriouseats.com')

    expect(updateEmailSettings).toHaveBeenCalledWith({
      sender_rules: [{ pattern: 'promo.example.com', mode: 'never' }, { pattern: 'mail.seriouseats.com', mode: 'always' }],
    })
    const promo = screen.getByLabelText('Sender rule for Deals <deals@promo.example.com>')
    await user.selectOptions(promo, 'remove|promo.example.com')
    expect(updateEmailSettings).toHaveBeenLastCalledWith({ sender_rules: [] })
  })

  // ai: claude-sonnet-5-5 | 2026-12-19
  it('says how many emails were found and how many wait because of the per-folder limit', async () => {
    getEmailScanStatus.mockResolvedValue({ ...runningSince(1_000), total: 15, found: 1596, waiting: 1515, per_folder_limit: 3 })

    renderWithProviders(<EmailScanTab />)

    expect(await screen.findByText(/Found 1,596 emails in your folders\./)).toHaveTextContent(
      'Found 1,596 emails in your folders. 1,515 are waiting for a later scan because Max per folder is 3. Raise it in Settings (0 means no limit) and scan again.',
    )
  })

  // ai: claude-sonnet-5-6 | 2026-12-27
  it('shows what went wrong, with the address to fix it as a link', async () => {
    const url = 'https://console.developers.google.com/apis/api/gmail.googleapis.com/overview?project=42'
    getEmailScanStatus.mockResolvedValue({
      ...runningSince(1_000),
      errors: [`The Gmail API isn't enabled. Enable it at ${url} , then try again.`],
    })

    renderWithProviders(<EmailScanTab />)

    expect(await screen.findByRole('link', { name: url })).toHaveAttribute('href', url)
    expect(screen.getByText('1 error')).toBeInTheDocument()
  })

  it('does not talk about waiting when nothing is held back, and uses the singular', async () => {
    getEmailScanStatus.mockResolvedValue({ ...runningSince(1_000), found: 1, waiting: 0, per_folder_limit: 0 })

    renderWithProviders(<EmailScanTab />)

    expect(await screen.findByText('Found 1 email in your folders.')).toBeInTheDocument()
    expect(screen.queryByText(/waiting/)).not.toBeInTheDocument()
  })

  it('says nothing about found emails before the folders have been listed', async () => {
    getEmailScanStatus.mockResolvedValue(runningSince(1_000))

    renderWithProviders(<EmailScanTab />)

    await screen.findByRole('heading', { name: 'Scanning Gmail…' })
    expect(screen.queryByText(/in your folders/)).not.toBeInTheDocument()
  })

  it('repeats it in the scan report', async () => {
    getEmailScanStatus.mockResolvedValue({ ...IDLE, total: 15, processed: 15, found: 40, waiting: 1, per_folder_limit: 3 })
    startEmailScan.mockResolvedValue({ status: 'started' })
    getEmailScanReport.mockResolvedValue({
      completed_at: '2026-12-19T12:00:00Z', total_processed: 15, imported: 0, no_recipe: 15, error_count: 0, already_scanned: 0,
      found: 40, waiting: 1, per_folder_limit: 3, entries: [],
    })
    const user = userEvent.setup()
    renderWithProviders(<EmailScanTab />)

    await user.click(await screen.findByRole('button', { name: /Scan Now/ }))
    await user.click(await screen.findByRole('button', { name: /View Report/ }))

    const notes = await screen.findAllByText(/Found 40 emails in your folders\. 1 is waiting/)
    expect(notes.length).toBeGreaterThan(0)
  })

  // ai: claude-sonnet-5-5 | 2026-12-20
  it('reports emails whose recipe is already in the book as their own outcome', async () => {
    getEmailScanStatus.mockResolvedValue({ ...IDLE, total: 2, processed: 2, duplicates: 1 })
    startEmailScan.mockResolvedValue({ status: 'started' })
    getEmailScanReport.mockResolvedValue({
      completed_at: '2026-12-19T12:00:00Z', total_processed: 2, imported: 1, no_recipe: 0, duplicates: 1, error_count: 0, already_scanned: 0,
      entries: [
        { result: 'imported', sender: 'A <a@x.com>', subject: 'Brunch', folder: 'Cooking', title: 'Pancakes', reason: null },
        { result: 'duplicate', sender: 'B <b@y.com>', subject: 'Crepes', folder: 'Cooking', title: 'Crepes', reason: 'Already in your recipe book as "Pancakes" (same ingredients)' },
      ],
    })
    const user = userEvent.setup()
    renderWithProviders(<EmailScanTab />)

    await user.click(await screen.findByRole('button', { name: /Scan Now/ }))
    expect(await screen.findByText('Already have it')).toBeInTheDocument()
    await user.click(await screen.findByRole('button', { name: /View Report/ }))

    expect(await screen.findByText(/1 already have it/)).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: /Already Have It/ }))
    expect(screen.getByText(/Already in your recipe book as "Pancakes"/)).toBeInTheDocument()
    expect(screen.queryByText('Brunch')).not.toBeInTheDocument()
  })

  it('ticks the elapsed time while a scan runs', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true })
    getEmailScanStatus.mockResolvedValue(runningSince(5_000))
    renderWithProviders(<EmailScanTab />)

    expect(await screen.findByText(/5s elapsed/)).toBeInTheDocument()

    await act(() => vi.advanceTimersByTimeAsync(3_000))

    expect(screen.getByText(/8s elapsed/)).toBeInTheDocument()
  })
})
