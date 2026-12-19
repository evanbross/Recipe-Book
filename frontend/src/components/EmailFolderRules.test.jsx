/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
// ai: claude-sonnet-5-5 | 2026-12-19
import { screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { getEmailFolders } from '../api/client'
import { renderWithProviders } from '../test/render'
import EmailFolderRules from './EmailFolderRules'

vi.mock('../api/client')

const FOLDERS = [
  { id: 'L1', name: 'Cooking' },
  { id: 'L2', name: 'Cooking/Dessert' },
  { id: 'L3', name: 'Newsletters' },
]

function setup(props = {}) {
  const handlers = { onLabelsChange: vi.fn(), onIgnoredLabelsChange: vi.fn(), onSenderRulesChange: vi.fn() }
  const view = renderWithProviders(
    <EmailFolderRules labels={[]} ignoredLabels={[]} senderRules={[]} {...handlers} {...props} />,
  )
  return { ...handlers, ...view }
}

describe('EmailFolderRules — folders', () => {
  beforeEach(() => {
    getEmailFolders.mockReset()
    getEmailFolders.mockResolvedValue(FOLDERS)
  })

  it('lists the Gmail folders, with sublabels under their parent', async () => {
    setup()

    expect(await screen.findByText('Cooking')).toBeInTheDocument()
    expect(screen.getByText('Dessert')).toBeInTheDocument()
    expect(screen.getByText('Newsletters')).toBeInTheDocument()
  })

  it('scans a folder, and clicking a chosen folder again clears the choice', async () => {
    const user = userEvent.setup()
    const first = setup()
    await user.click(await screen.findByRole('button', { name: 'Scan Newsletters' }))
    expect(first.onLabelsChange).toHaveBeenLastCalledWith(['Newsletters'])
    expect(first.onIgnoredLabelsChange).toHaveBeenLastCalledWith([])
    first.unmount()

    const second = setup({ labels: ['Newsletters'] })
    const button = await screen.findByRole('button', { name: 'Scan Newsletters' })
    expect(button).toHaveAttribute('aria-pressed', 'true')
    await user.click(button)
    expect(second.onLabelsChange).toHaveBeenLastCalledWith([])
  })

  it('ignoring a folder takes it out of the scanned ones', async () => {
    const user = userEvent.setup()
    const { onLabelsChange, onIgnoredLabelsChange } = setup({ labels: ['Cooking', 'Newsletters'] })

    await user.click(await screen.findByRole('button', { name: 'Ignore Newsletters' }))

    expect(onLabelsChange).toHaveBeenLastCalledWith(['Cooking'])
    expect(onIgnoredLabelsChange).toHaveBeenLastCalledWith(['Newsletters'])
  })

  it('says what a sublabel gets from its parent, and that ignoring wins', async () => {
    setup({ labels: ['Cooking'], ignoredLabels: ['Newsletters'] })
    expect(await screen.findByText('Scanned, under Cooking')).toBeInTheDocument()
    expect(screen.queryByText(/Ignored, under/)).not.toBeInTheDocument()
  })

  it('shows a scanned folder under an ignored parent as ignored', async () => {
    setup({ labels: ['Cooking/Dessert'], ignoredLabels: ['Cooking'] })
    expect(await screen.findByText('Ignored, under Cooking')).toBeInTheDocument()
  })

  it('keeps a chosen folder that Gmail no longer has, so it can be removed', async () => {
    const user = userEvent.setup()
    const { onLabelsChange } = setup({ labels: ['Old label'] })

    expect(await screen.findByText(/not in Gmail/)).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: 'Remove Old label' }))

    expect(onLabelsChange).toHaveBeenLastCalledWith([])
  })

  it('falls back to typed label names when the folders cannot be loaded', async () => {
    getEmailFolders.mockRejectedValue(new Error('offline'))
    const user = userEvent.setup()
    const { onLabelsChange } = setup({ labels: ['Dinner'] })

    expect(await screen.findByText(/could not be loaded/)).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Remove Dinner' })).toBeInTheDocument()
    await user.type(screen.getByLabelText('Add label'), '  Baking {Enter}')

    expect(onLabelsChange).toHaveBeenLastCalledWith(['Dinner', 'Baking'])
  })
})

describe('EmailFolderRules — senders', () => {
  beforeEach(() => {
    getEmailFolders.mockReset()
    getEmailFolders.mockResolvedValue(FOLDERS)
  })

  it('adds a rule for what was typed, in the form the server keeps', async () => {
    const user = userEvent.setup()
    const { onSenderRulesChange } = setup({ senderRules: [{ pattern: 'a.com', mode: 'never' }] })

    await user.type(screen.getByLabelText('Sender address or domain'), ' @SeriousEats.com ')
    await user.click(screen.getByRole('button', { name: 'Add sender rule' }))

    expect(onSenderRulesChange).toHaveBeenLastCalledWith([
      { pattern: 'a.com', mode: 'never' },
      { pattern: 'seriouseats.com', mode: 'always' },
    ])
  })

  it('adds a never rule, and adds nothing for a blank field', async () => {
    const user = userEvent.setup()
    const { onSenderRulesChange } = setup()

    await user.click(screen.getByRole('button', { name: 'Add sender rule' }))
    expect(onSenderRulesChange).not.toHaveBeenCalled()

    await user.selectOptions(screen.getByLabelText('New rule'), 'never')
    await user.type(screen.getByLabelText('Sender address or domain'), 'promo@example.com{Enter}')
    expect(onSenderRulesChange).toHaveBeenLastCalledWith([{ pattern: 'promo@example.com', mode: 'never' }])
  })

  it('changes a rule in place and removes one', async () => {
    const user = userEvent.setup()
    const rules = [{ pattern: 'a.com', mode: 'always' }, { pattern: 'b.com', mode: 'never' }]
    const { onSenderRulesChange } = setup({ senderRules: rules })

    await user.selectOptions(screen.getByLabelText('Rule for a.com'), 'never')
    expect(onSenderRulesChange).toHaveBeenLastCalledWith([{ pattern: 'b.com', mode: 'never' }, { pattern: 'a.com', mode: 'never' }])

    await user.click(screen.getByRole('button', { name: 'Remove rule for b.com' }))
    expect(onSenderRulesChange).toHaveBeenLastCalledWith([{ pattern: 'a.com', mode: 'always' }])
  })
})
