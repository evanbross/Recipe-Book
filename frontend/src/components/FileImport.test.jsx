/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
// ai: claude-sonnet-5-5 | 2026-12-19
import { screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import toast from 'react-hot-toast'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { captureFromFile, captureFromImage } from '../api/client'
import { renderWithProviders } from '../test/render'
import FileImport from './FileImport'

vi.mock('../api/client')
vi.mock('react-hot-toast', () => ({ default: { error: vi.fn(), success: vi.fn() } }))

const pdf = (name = 'soup.pdf') => new File(['%PDF'], name, { type: 'application/pdf', lastModified: 1 })
const photo = (name = 'pie.png') => new File(['png'], name, { type: 'image/png', lastModified: 1 })
const note = (name = 'stew.txt') => new File(['Stew'], name, { type: 'text/plain', lastModified: 1 })

async function choose(user, ...files) {
  await user.upload(screen.getByLabelText('Recipe files'), files)
}

describe('FileImport', () => {
  const onSingleImported = vi.fn()

  beforeEach(() => {
    vi.clearAllMocks()
    captureFromFile.mockImplementation(async (file) => ({ id: 10, title: `From ${file.name}` }))
    captureFromImage.mockImplementation(async (file) => ({ id: 11, title: `Photo ${file.name}` }))
  })

  it('lists the chosen files and offers nothing to import before any are chosen', async () => {
    const user = userEvent.setup()
    renderWithProviders(<FileImport onSingleImported={onSingleImported} />)
    expect(screen.getByRole('button', { name: /^Import/ })).toBeDisabled()

    await choose(user, pdf(), note())

    expect(screen.getByText('soup.pdf')).toBeInTheDocument()
    expect(screen.getByText('stew.txt')).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Import 2 files' })).toBeEnabled()
  })

  it('sends photos to the photo route and PDFs and text to the file route, then links each recipe', async () => {
    const user = userEvent.setup()
    renderWithProviders(<FileImport onSingleImported={onSingleImported} />)
    await choose(user, pdf(), photo(), note())

    await user.click(screen.getByRole('button', { name: 'Import 3 files' }))

    await waitFor(() => expect(screen.getByRole('link', { name: 'Photo pie.png' })).toBeInTheDocument())
    expect(captureFromFile.mock.calls.map(([file]) => file.name)).toEqual(['soup.pdf', 'stew.txt'])
    expect(captureFromImage.mock.calls.map(([file]) => file.name)).toEqual(['pie.png'])
    expect(screen.getByRole('link', { name: 'From soup.pdf' })).toHaveAttribute('href', '/recipes/10')
    expect(toast.success).toHaveBeenCalledWith('3 recipes imported.')
    expect(onSingleImported).not.toHaveBeenCalled()
  })

  it('carries on past a file that fails, shows why, and retries only the failed one', async () => {
    captureFromFile.mockImplementationOnce(async () => {
      throw { response: { data: { detail: 'Claude extraction failed.' } } }
    })
    const user = userEvent.setup()
    renderWithProviders(<FileImport onSingleImported={onSingleImported} />)
    await choose(user, pdf('bad.pdf'), note())

    await user.click(screen.getByRole('button', { name: 'Import 2 files' }))
    await screen.findByText('Claude extraction failed.')
    expect(screen.getByRole('link', { name: 'From stew.txt' })).toBeInTheDocument()
    expect(toast.success).toHaveBeenCalledWith('1 recipe imported.')

    await user.click(screen.getByRole('button', { name: 'Import 1 file' }))
    await waitFor(() => expect(screen.getByRole('link', { name: 'From bad.pdf' })).toBeInTheDocument())
    expect(captureFromFile).toHaveBeenCalledTimes(3)
    expect(captureFromFile.mock.calls.filter(([file]) => file.name === 'stew.txt')).toHaveLength(1)
  })

  it('hands a single imported file to the page so it can be tagged', async () => {
    const user = userEvent.setup()
    renderWithProviders(<FileImport onSingleImported={onSingleImported} />)
    await choose(user, pdf())

    await user.click(screen.getByRole('button', { name: 'Import 1 file' }))

    await waitFor(() => expect(onSingleImported).toHaveBeenCalledWith({ id: 10, title: 'From soup.pdf' }))
    expect(toast.success).toHaveBeenCalledWith('Recipe extracted!')
  })

  it('does not list the same file twice and lets a file be removed before importing', async () => {
    const user = userEvent.setup()
    renderWithProviders(<FileImport onSingleImported={onSingleImported} />)
    await choose(user, pdf(), note())
    await choose(user, pdf())

    expect(screen.getAllByText('soup.pdf')).toHaveLength(1)
    await user.click(screen.getByRole('button', { name: 'Remove soup.pdf' }))
    expect(screen.queryByText('soup.pdf')).not.toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Import 1 file' })).toBeEnabled()
  })
})
