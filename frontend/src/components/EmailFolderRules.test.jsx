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
    <EmailFolderRules labels={[]} ignoredLabels={[]} senderRules={[]} inbox={{ scan: false, unreadOnly: true, lookback: '30' }} onInboxChange={() => {}} {...handlers} {...props} />,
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

  it('ticking a folder scans it and what is below it', async () => {
    const user = userEvent.setup()
    const { onLabelsChange, onIgnoredLabelsChange } = setup()

    await user.click(await screen.findByRole('checkbox', { name: 'Cooking' }))

    expect(onLabelsChange).toHaveBeenLastCalledWith(['Cooking'])
    expect(onIgnoredLabelsChange).toHaveBeenLastCalledWith([])
  })

  it('unticking a ticked folder clears the choice', async () => {
    const user = userEvent.setup()
    const { onLabelsChange } = setup({ labels: ['Newsletters'] })

    const box = await screen.findByRole('checkbox', { name: 'Newsletters' })
    expect(box).toBeChecked()
    await user.click(box)

    expect(onLabelsChange).toHaveBeenLastCalledWith([])
  })

  it('unticking a subfolder of a ticked folder leaves the folder ticked and holds the subfolder back', async () => {
    const user = userEvent.setup()
    const { onLabelsChange, onIgnoredLabelsChange } = setup({ labels: ['Cooking'] })

    await user.click(await screen.findByRole('checkbox', { name: 'Cooking/Dessert' }))

    expect(onLabelsChange).toHaveBeenLastCalledWith(['Cooking'])
    expect(onIgnoredLabelsChange).toHaveBeenLastCalledWith(['Cooking/Dessert'])
  })

  it('shows what a saved choice means for each folder', async () => {
    setup({ labels: ['Cooking'], ignoredLabels: ['Cooking/Dessert'] })

    expect(await screen.findByRole('checkbox', { name: 'Cooking' })).toHaveProperty('indeterminate', true)
    expect(screen.getByRole('checkbox', { name: 'Cooking/Dessert' })).not.toBeChecked()
    expect(screen.getByRole('checkbox', { name: 'Newsletters' })).not.toBeChecked()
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
