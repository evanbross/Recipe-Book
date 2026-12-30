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
import { Route, Routes } from 'react-router-dom'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import {
  getImageCandidates, getRecipe, getRecipePhotos, updateRecipePhoto,
} from '../api/client'
import { renderWithProviders } from '../test/render'
import RecipeDetail from './RecipeDetail'

vi.mock('../api/client')

describe('RecipeDetail', () => {
  beforeEach(() => {
    getRecipePhotos.mockResolvedValue([])
    getImageCandidates.mockResolvedValue([])
  })

  // ai: claude-sonnet-5-6 | 2026-12-29
  it('says who the recipe came from', async () => {
    getRecipe.mockResolvedValue({
      id: 3, title: 'Steak', source_type: 'email', source_originator: 'Gusto Della Vita', tags: [],
      ingredients: null, instructions: null,
    })
    renderWithProviders(
      <Routes><Route path="/recipes/:id" element={<RecipeDetail />} /></Routes>,
      { route: '/recipes/3' },
    )

    expect(await screen.findByText('Email: Gusto Della Vita')).toBeInTheDocument()
  })

  // ai: claude-sonnet-5-6 | 2026-12-29
  it('shows step photos under their step, the rest in the gallery, and reassigns one', async () => {
    getRecipe.mockResolvedValue({
      id: 5, title: 'Meatloaf', source_type: 'email', ingredients: null, tags: [], image_url: '/main.jpg',
      instructions: 'Mix:\n1. Combine.\nSmoke:\n1. Smoke it.',
    })
    const photo = (id, step, is_main = false) => ({
      id, step, is_main, url: `/p${id}.jpg`, thumbnail_url: `/t${id}.jpg`,
    })
    getRecipePhotos.mockResolvedValue([photo(1, null, true), photo(2, 2), photo(3, null), photo(4, 9)])
    updateRecipePhoto.mockResolvedValue([])
    renderWithProviders(
      <Routes><Route path="/recipes/:id" element={<RecipeDetail />} /></Routes>,
      { route: '/recipes/5' },
    )

    const step = await screen.findByRole('img', { name: 'Step 2' })
    expect(step.closest('li')).toHaveTextContent('Smoke it.')
    expect(screen.getByRole('img', { name: 'Meatloaf 2' })).toHaveAttribute('src', '/t3.jpg')
    expect(screen.getByRole('img', { name: 'Meatloaf 3' })).toHaveAttribute('src', '/t4.jpg')

    await userEvent.click(screen.getByRole('button', { name: 'Edit photos' }))
    await userEvent.selectOptions(screen.getByLabelText('Step shown in photo 3'), 'Step 1')

    await waitFor(() => expect(updateRecipePhoto).toHaveBeenCalledWith('5', 3, { step: 1 }))
  })
  // ai: claude-sonnet-5-6 | 2026-12-30
  it('chooses the main photo from under the main picture', async () => {
    getRecipe.mockResolvedValue({
      id: 5, title: 'Bacon Candy', source_type: 'email', ingredients: null, instructions: null, tags: [],
      image_url: '/p1.jpg',
    })
    const photo = (id, is_main) => ({ id, is_main, step: null, url: `/p${id}.jpg`, thumbnail_url: `/t${id}.jpg` })
    getRecipePhotos.mockResolvedValue([photo(1, true), photo(2, false)])
    updateRecipePhoto.mockResolvedValue([photo(1, false), photo(2, true)])
    renderWithProviders(
      <Routes><Route path="/recipes/:id" element={<RecipeDetail />} /></Routes>,
      { route: '/recipes/5' },
    )

    await userEvent.click(await screen.findByRole('button', { name: 'Select Main Photo' }))
    expect(screen.getByRole('button', { name: 'Use photo 1 as the main photo' })).toBeDisabled()
    await userEvent.click(screen.getByRole('button', { name: 'Use photo 2 as the main photo' }))

    expect(updateRecipePhoto).toHaveBeenCalledWith('5', 2, { main: true })
    await waitFor(() => expect(screen.queryByRole('button', { name: /as the main photo/ })).not.toBeInTheDocument())
  })

  // ai: claude-sonnet-5-6 | 2026-12-28
  it('shows each instruction section under its heading, numbered by the list alone', async () => {
    getRecipe.mockResolvedValue({
      id: 5, title: 'Noodles', source_type: 'web', ingredients: null, tags: [],
      instructions: 'Prepare:\n1. Soak the noodles.\n2. Beat the eggs.\nPut it together:\n1. Stir-fry.',
    })
    renderWithProviders(
      <Routes><Route path="/recipes/:id" element={<RecipeDetail />} /></Routes>,
      { route: '/recipes/5' },
    )

    expect(await screen.findByRole('heading', { name: 'Prepare' })).toBeInTheDocument()
    expect(screen.getByRole('heading', { name: 'Put it together' })).toBeInTheDocument()
    const lists = screen.getAllByRole('list')
    const steps = lists.map(list => [...list.querySelectorAll('li')].map(item => item.textContent))
    expect(steps).toContainEqual(['Soak the noodles.', 'Beat the eggs.'])
    expect(steps).toContainEqual(['Stir-fry.'])
  })

  it('links each tag to a search filtered by that tag id', async () => {
    getRecipe.mockResolvedValue({
      id: 5, title: 'Cacio e Pepe', source_type: 'manual', ingredients: null, instructions: null,
      tags: [{ id: 10, name: 'Italian', slug: 'italian', category_id: 1 }],
    })

    renderWithProviders(
      <Routes><Route path="/recipes/:id" element={<RecipeDetail />} /></Routes>,
      { route: '/recipes/5' },
    )

    // Search.jsx reads ?tag_ids= (comma-separated ids); a slug param is ignored.
    expect(await screen.findByRole('link', { name: 'Italian' })).toHaveAttribute('href', '/search?tag_ids=10')
  })
})
