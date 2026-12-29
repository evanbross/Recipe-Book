/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
// ai: claude-opus-5-5 | 2026-11-14
import { screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import toast from 'react-hot-toast'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import {
  getEmailAuthStatus, getEmailFolders, getEmailSettings, getHousehold, getMe, getWatchedSites, updateEmailSettings,
} from '../api/client'
import { renderWithProviders } from '../test/render'
import Settings from './Settings'

vi.mock('../api/client')
vi.mock('react-hot-toast', () => ({ default: { error: vi.fn(), success: vi.fn() } }))

const SAVED = {
  auto_import: false,
  labels: ['Dinner', 'Baking'],
  scan_inbox: true,
  inbox_unread_only: true,
  inbox_lookback_days: 14,
  max_per_folder: 25,
  ignored_labels: ['Newsletters'],
  sender_rules: [{ pattern: 'seriouseats.com', mode: 'always' }],
}

// ai: claude-opus-5-5 | 2026-11-17
const ME = { user: { id: 1, email: 'owner@example.com', display_name: 'Owner' }, household: { id: 1, name: 'Home' }, role: 'owner' }
const HOUSEHOLD = {
  id: 1,
  name: 'Home',
  members: [
    { user_id: 1, email: 'owner@example.com', display_name: 'Owner', role: 'owner' },
    { user_id: 2, email: 'cook@example.com', display_name: null, role: 'member' },
  ],
  invites: [{ id: 7, email: 'guest@example.com', created_at: '2026-11-17T00:00:00Z' }],
}

const updatePayloads = () => updateEmailSettings.mock.calls.map(([variables]) => variables)

describe('Settings — email scan form', () => {
  beforeEach(() => {
    getEmailAuthStatus.mockResolvedValue({ authenticated: true })
    getEmailSettings.mockResolvedValue(SAVED)
    getEmailFolders.mockRejectedValue(new Error('offline'))
    getWatchedSites.mockResolvedValue([])
    getMe.mockResolvedValue(ME)  // ai: claude-opus-5-5 | 2026-11-17
    getHousehold.mockResolvedValue(HOUSEHOLD)
    updateEmailSettings.mockImplementation((data) => Promise.resolve(data))
  })

  it('fills the form from the saved settings', async () => {
    renderWithProviders(<Settings />, { route: '/settings#gmail' })

    expect(await screen.findByLabelText('Inbox lookback')).toHaveValue(14)
    expect(screen.getByLabelText('Max per folder')).toHaveValue(25)
    expect(screen.getByRole('checkbox', { name: /Auto-import/ })).not.toBeChecked()
    expect(screen.getByRole('checkbox', { name: 'Inbox' })).toBeChecked()
    expect(screen.getByRole('checkbox', { name: 'Only unread mail' })).toBeChecked()
    expect(screen.getByRole('button', { name: 'Remove Dinner' })).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Remove Baking' })).toBeInTheDocument()
  })

  it('saves the edited values', async () => {
    const user = userEvent.setup()
    renderWithProviders(<Settings />, { route: '/settings#gmail' })
    const lookback = await screen.findByLabelText('Inbox lookback')

    await user.clear(lookback)
    await user.type(lookback, '7')
    await user.click(screen.getByRole('checkbox', { name: 'Only unread mail' }))
    await user.click(screen.getByRole('button', { name: 'Remove Baking' }))
    await user.click(screen.getByRole('button', { name: /Save Settings/ }))

    await waitFor(() => expect(updatePayloads()).toEqual([{ ...SAVED, labels: ['Dinner'], inbox_lookback_days: 7, inbox_unread_only: false }]))
  })

  // ai: claude-sonnet-5-5 | 2026-12-19
  it('shows the saved sender rules and ignored folders, and saves a changed set', async () => {
    getEmailFolders.mockReset()
    getEmailFolders.mockResolvedValue([{ id: 'L1', name: 'Dinner' }, { id: 'L2', name: 'Newsletters' }])
    const user = userEvent.setup()
    renderWithProviders(<Settings />, { route: '/settings#gmail' })

    expect(await screen.findByLabelText('Rule for seriouseats.com')).toHaveValue('always')
    expect(await screen.findByRole('checkbox', { name: 'Newsletters' })).not.toBeChecked()
    await user.type(screen.getByLabelText('Sender address or domain'), 'promo.example.com')
    await user.selectOptions(screen.getByLabelText('New rule'), 'never')
    await user.click(screen.getByRole('button', { name: 'Add sender rule' }))
    expect(screen.getByRole('checkbox', { name: 'Dinner' })).toBeChecked()
    await user.click(screen.getByRole('checkbox', { name: 'Dinner' }))
    await user.click(screen.getByRole('button', { name: /Save Settings/ }))

    await waitFor(() => expect(updatePayloads()).toEqual([{
      ...SAVED,
      labels: ['Baking'],
      ignored_labels: ['Newsletters'],
      sender_rules: [{ pattern: 'seriouseats.com', mode: 'always' }, { pattern: 'promo.example.com', mode: 'never' }],
    }]))
  })

  // ai: claude-sonnet-5-5 | 2026-12-19
  it("tells the user why a sender rule was refused, in the server's words", async () => {
    updateEmailSettings.mockRejectedValue({
      response: { data: { detail: [{ loc: ['body', 'sender_rules'], msg: 'Enter an email address or a domain.' }] } },
    })
    const user = userEvent.setup()
    renderWithProviders(<Settings />, { route: '/settings#gmail' })

    await user.click(await screen.findByRole('button', { name: /Save Settings/ }))

    await waitFor(() => expect(toast.error).toHaveBeenCalledWith('sender_rules: Enter an email address or a domain.'))
  })

  it('rejects an empty lookback without saving', async () => {
    // Out-of-range numbers are already stopped by the input's native min/max
    // validation; an empty field passes that (not `required`) and reaches the JS check.
    const user = userEvent.setup()
    renderWithProviders(<Settings />, { route: '/settings#gmail' })
    const lookback = await screen.findByLabelText('Inbox lookback')

    await user.clear(lookback)
    await user.click(screen.getByRole('button', { name: /Save Settings/ }))

    expect(toast.error).toHaveBeenCalledWith('Enter a valid number of days (minimum 1).')
    expect(updateEmailSettings).not.toHaveBeenCalled()
  })

  it('re-syncs the form when the settings are refetched after a save', async () => {
    const user = userEvent.setup()
    renderWithProviders(<Settings />, { route: '/settings#gmail' })
    const maxPerFolder = await screen.findByLabelText('Max per folder')
    // The server normalizes what it stores; the refetch must win over local state.
    getEmailSettings.mockResolvedValue({ ...SAVED, max_per_folder: 100 })

    await user.click(screen.getByRole('button', { name: /Save Settings/ }))

    await waitFor(() => expect(maxPerFolder).toHaveValue(100))
  })
})

// ai: claude-sonnet-5-6 | 2026-12-29
describe('Settings — section tree', () => {
  beforeEach(() => {
    getEmailAuthStatus.mockResolvedValue({ authenticated: false })
    getWatchedSites.mockResolvedValue([])
    getMe.mockResolvedValue(ME)
    getHousehold.mockResolvedValue(HOUSEHOLD)
  })

  it('shows one section at a time, chosen from the tree', async () => {
    const user = userEvent.setup()
    renderWithProviders(<Settings />, { route: '/settings' })
    expect(screen.queryByRole('heading', { name: 'Watch List' })).not.toBeInTheDocument()

    await user.click(screen.getByRole('link', { name: 'Watch list' }))

    expect(screen.getByRole('heading', { name: 'Watch List' })).toBeInTheDocument()
    expect(screen.queryByRole('heading', { name: /Household/ })).not.toBeInTheDocument()
    expect(screen.getByRole('link', { name: 'Watch list' })).toHaveAttribute('aria-current', 'location')
  })

  it('opens the section holding a linked subsection, and hides admin-only entries from others', async () => {
    renderWithProviders(<Settings />, { route: '/settings#passkeys' })

    expect(await screen.findByRole('heading', { name: 'Sign-in methods' })).toBeInTheDocument()
    expect(screen.queryByRole('link', { name: 'Outgoing mail' })).not.toBeInTheDocument()
  })

  it('offers outgoing mail to an administrator', async () => {
    getMe.mockResolvedValue({ ...ME, is_admin: true })
    renderWithProviders(<Settings />, { route: '/settings' })

    expect(await screen.findByRole('link', { name: 'Outgoing mail' })).toBeInTheDocument()
  })

  it('opens sign-in methods when Google sends the browser back', () => {
    renderWithProviders(<Settings />, { route: '/settings?linked=google' })

    expect(screen.getByRole('link', { name: 'Sign-in methods' })).toHaveAttribute('aria-current', 'location')
  })
})
