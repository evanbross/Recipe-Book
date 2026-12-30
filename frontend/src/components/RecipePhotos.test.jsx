/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
// ai: claude-sonnet-5-6 | 2026-12-30
import { fireEvent, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import toast from 'react-hot-toast'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { addRecipePhoto, getImageCandidates, uploadRecipePhoto } from '../api/client'
import { renderWithProviders } from '../test/render'
import PhotoManager from './RecipePhotos'

vi.mock('../api/client')
vi.mock('react-hot-toast', () => ({ default: { error: vi.fn(), success: vi.fn() } }))

const png = () => new File(['png'], 'pie.png', { type: 'image/png' })

// Call after userEvent.setup(), which installs a clipboard of its own.
function clipboardHolds(...types) {
  const read = vi.fn().mockResolvedValue([{ types, getType: async (type) => new Blob(['x'], { type }) }])
  Object.defineProperty(navigator, 'clipboard', { value: { read }, configurable: true })
}

describe('PhotoManager: adding a photo', () => {
  beforeEach(() => {
    vi.clearAllMocks()
    getImageCandidates.mockResolvedValue([])
    uploadRecipePhoto.mockResolvedValue([])
    addRecipePhoto.mockResolvedValue([])
  })

  const show = () => renderWithProviders(<PhotoManager recipeId="5" photos={[]} stepCount={0} />)

  it('uploads a chosen file', async () => {
    const user = userEvent.setup()
    show()
    const file = png()

    await user.upload(screen.getByLabelText('From a file'), file)

    await waitFor(() => expect(uploadRecipePhoto).toHaveBeenCalledWith('5', file))
  })

  it('adds the picture at a web address, then empties the box', async () => {
    const user = userEvent.setup()
    show()
    const box = screen.getByLabelText('From a web address')

    await user.type(box, 'https://example.com/pie.jpg')
    await user.click(screen.getByRole('button', { name: 'Add from URL' }))

    expect(addRecipePhoto).toHaveBeenCalledWith('5', 'https://example.com/pie.jpg')
    await waitFor(() => expect(box).toHaveValue(''))
  })

  it('keeps the address and says why when the server cannot fetch it', async () => {
    addRecipePhoto.mockRejectedValue({ response: { data: { detail: 'Failed to fetch image: 404' } } })
    const user = userEvent.setup()
    show()
    const box = screen.getByLabelText('From a web address')

    await user.type(box, 'https://example.com/gone.jpg')
    await user.click(screen.getByRole('button', { name: 'Add from URL' }))

    await waitFor(() => expect(toast.error).toHaveBeenCalledWith('Failed to fetch image: 404'))
    expect(box).toHaveValue('https://example.com/gone.jpg')
  })

  it('uploads the picture on the clipboard', async () => {
    const user = userEvent.setup()
    clipboardHolds('text/html', 'image/png')
    show()

    await user.click(screen.getByRole('button', { name: 'Paste from clipboard' }))

    await waitFor(() => expect(uploadRecipePhoto).toHaveBeenCalled())
    expect(uploadRecipePhoto.mock.calls[0][1].type).toBe('image/png')
  })

  it('says so when the clipboard has no picture', async () => {
    const user = userEvent.setup()
    clipboardHolds('text/plain')
    show()

    await user.click(screen.getByRole('button', { name: 'Paste from clipboard' }))

    await waitFor(() => expect(toast.error).toHaveBeenCalledWith('There is no picture on the clipboard'))
    expect(uploadRecipePhoto).not.toHaveBeenCalled()
  })

  it('uploads a picture pasted with the keyboard and ignores pasted text', async () => {
    show()
    const file = png()

    fireEvent.paste(document, { clipboardData: { files: [] } })
    fireEvent.paste(document, { clipboardData: { files: [file] } })

    await waitFor(() => expect(uploadRecipePhoto).toHaveBeenCalledWith('5', file))
    expect(uploadRecipePhoto).toHaveBeenCalledTimes(1)
  })
})
